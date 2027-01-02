use super::*;

fn reader() -> Reader {
    Reader {
        context: None,
        store: None,
        config: Arc::new(crate::pass::Settings::default().into()),
        projects: Default::default(),
        gate: Default::default(),
        packs: Default::default(),
    }
}

fn request(method: &str, params: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"method": method, "params": params})).unwrap()
}

fn params() -> Value {
    json!({"session": {"harness": "opencode", "session": "plugin"}, "purpose": "bias", "budget_tokens": 32768})
}

#[tokio::test]
async fn context_read_does_not_wait_for_a_busy_reader() {
    let fixture = Fixture::new();
    let reads = ContextRead::new(
        fixture.reader.context.clone(),
        fixture.reader.store.clone(),
        Arc::clone(&fixture.reader.config),
        Arc::clone(&fixture.reader.projects),
        Arc::clone(&fixture.reader.gate),
        Arc::clone(&fixture.reader.packs),
    );
    let (entered, entered_rx) = oneshot::channel();
    let (release, release_rx) = mpsc::channel();
    assert!(reads.tx.send(Command::Block(entered, release_rx)).is_ok());
    entered_rx.await.unwrap();

    let body = request("context.memories", params());
    let result = tokio::time::timeout(Duration::from_secs(120), reads.read(&body)).await;
    drop(release);
    let answer = result
        .expect("the second request waited for a busy reader")
        .unwrap();
    assert_eq!(answer["memories"].as_array().unwrap().len(), 3);
}

#[test]
fn context_read_describe_lists_the_three_read_ops_without_a_store() {
    let answer = reader().read(&request("role.describe", json!({}))).unwrap();
    assert_eq!(answer["majors"][0]["version"], "mc-context-read/v1");
    assert_eq!(
        answer["majors"][0]["ops"],
        json!(["context.memories", "context.summaries", "context.recent"])
    );
}

#[test]
fn context_read_purpose_is_a_closed_set() {
    for purpose in [json!("everything"), json!(""), json!(true), Value::Null] {
        let mut p = params();
        p["purpose"] = purpose;
        let error = reader().read(&request("context.memories", p)).unwrap_err();
        assert_eq!(error.code, "invalid_params");
        assert_eq!(error.detail.unwrap()["field"], "purpose");
    }
}

#[test]
fn context_read_budget_requires_an_integer_in_range() {
    for budget in [
        json!(0),
        json!(-1),
        json!(32769),
        json!(1.5),
        json!("100"),
        Value::Null,
    ] {
        for method in OPS {
            let mut p = params();
            if method != "context.memories" {
                p.as_object_mut().unwrap().remove("purpose");
            }
            p["budget_tokens"] = budget.clone();
            let error = reader().read(&request(method, p)).unwrap_err();
            assert_eq!(error.code, "invalid_params");
            assert_eq!(error.detail.unwrap()["field"], "budget_tokens");
        }
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    reader: Reader,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch("INSERT INTO session_meta(session_id,harness) VALUES('plugin','opencode'),('empty','pi');
                INSERT INTO session_projects VALUES('plugin','opencode','own',0);
                INSERT INTO workspaces(id,name,created_at,updated_at) VALUES(1,'Workspace',0,0);
                INSERT INTO workspace_members VALUES(1,'own','Alpha','/a',0),(1,'other','Beta','/b',0);").unwrap();
            for (id, project, category, content, importance, status) in [
                (1, "own", "CONSTRAINTS", "Oversized fact ".repeat(300), 100, "active"),
                (2, "own", "PROJECT_RULES", "Ada maintains the parser".into(), 80, "active"),
                (3, "other", "CONSTRAINTS", "Lin maintains the reader".into(), 10, "permanent"),
                (4, "other", "PROJECT_RULES", "PRIVATE FOREIGN FACT".into(), 100, "active"),
                (5, "own", "CONSTRAINTS", "EXPIRED FACT".into(), 100, "active"),
                (6, "own", "CONSTRAINTS", "ARCHIVED FACT".into(), 100, "archived"),
            ] {
                conn.execute("INSERT INTO memories(id,level, owner_id,category, origin_category,content,normalized_hash,shareable,scope,importance,status,expires_at,first_seen_at,created_at,updated_at,last_seen_at) VALUES(?1,'project', ?2,CASE ?3 WHEN 'PROJECT_RULES' THEN 'swe:project-rules' WHEN 'ARCHITECTURE' THEN 'swe:architecture' WHEN 'CONSTRAINTS' THEN 'swe:constraints' WHEN 'CONFIG_VALUES' THEN 'swe:config-values' WHEN 'NAMING' THEN 'swe:naming' WHEN 'USER_DIRECTIVES' THEN 'swe:project-rules' WHEN 'USER_PREFERENCES' THEN 'swe:project-rules' WHEN 'CONFIG_DEFAULTS' THEN 'swe:config-values' WHEN 'ARCHITECTURE_DECISIONS' THEN 'swe:architecture' WHEN 'ENVIRONMENT' THEN 'swe:config-values' WHEN 'WORKFLOW_RULES' THEN 'swe:project-rules' WHEN 'KNOWN_ISSUES' THEN 'swe:constraints' ELSE 'mc:unmapped' END, ?3,?4,?5,1,'project',?6,?7,?8,0,0,0,0)", params![id,project,category,content,format!("hash-{id}"),importance,status,if id == 5 {Some(1)} else {None}]).unwrap();
            }
            // Beta shares one memory with the workspace.
            conn.execute_batch("UPDATE memories SET level='workspace', owner_id='1', source_project_id='other' WHERE id=3").unwrap();
            for sequence in 0..12 {
                conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,p1,p2,p3,p4,importance,created_at) VALUES('plugin','opencode',?1,?2,?3,?4,'flat','verbose fact','short fact','anchor fact','tiny fact',50,0)", params![sequence, sequence*10+1,sequence*10+10,format!("Summary {sequence}")]).unwrap();
            }
        });
        drop(db);
        // The session's Setup recorded Entorhinal's workspace "1" for it.
        let store = dir.path().join("sessions.db");
        drop(crate::store::Store::open(&store).unwrap());
        let mut coding = crate::memory_profile::visibility_tests::coding_context();
        coding.workspace_id = Some("1".into());
        rusqlite::Connection::open(&store)
            .unwrap()
            .execute(
                "INSERT INTO memory_contexts (runner, harness, session, context) VALUES ('test', 'opencode', 'plugin', ?1)",
                [serde_json::to_string(&coding).unwrap()],
            )
            .unwrap();
        let reader = Reader {
            context: Some(path),
            store: Some(store),
            ..reader()
        };
        Self { _dir: dir, reader }
    }

    fn read(&self, method: &str, mut p: Value) -> Value {
        if method == "context.summaries" {
            p.as_object_mut().unwrap().remove("purpose");
        }
        self.reader.read(&request(method, p)).unwrap()
    }
}

#[test]
fn bias_has_no_rows_without_a_checked_session_reader() {
    let fixture = Fixture::new();
    rusqlite::Connection::open(fixture.reader.store.as_ref().unwrap())
        .unwrap()
        .execute("DELETE FROM memory_contexts", [])
        .unwrap();
    assert_eq!(
        fixture.read("context.memories", params())["memories"],
        json!([])
    );
}

#[test]
fn context_read_uses_frozen_summary_attribution_after_the_stretch_row_is_gone() {
    let fixture = Fixture::new();
    let key = SessionRef::new("test", "opencode", "plugin");
    let baseline = head::Baseline {
        m0: "<session-history>\n## 1-110\nFrozen narrative\n\n## 111-120 · Summary 11\nanchor fact\n</session-history>".into(),
        through_sequence: 11,
        summary_items: head::SummaryItems::new(vec![head::SummaryItem {
            compartment_id: "11".into(),
            tier: 3,
            tokens: 13,
        }]),
        printed_stretches: vec![crate::summary::stretch::print::PrintedStretch {
            stretch_index: 1,
            first_message: 1,
            last_message: 110,
            level: 1,
            tokens: 10,
        }].into(),
        ..Default::default()
    };
    crate::store::Store::open(fixture.reader.store.as_ref().unwrap())
        .unwrap()
        .save(
            &key,
            &crate::store::Durable {
                baseline: Some(Arc::new(baseline)),
                ..Default::default()
            },
        )
        .unwrap();
    // The current store has every original summary and no stretch row. The
    // replayed block still shows the stretch and one ordinary summary.
    let folded = fixture.read("context.summaries", params());
    let items = folded["summaries"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "11");
    assert!(items[0]["text"].as_str().unwrap().contains("anchor fact"));
    let mut newest = params();
    newest["newest"] = json!(3);
    let newest = fixture.read("context.summaries", newest);
    let items = newest["summaries"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "11");

    // Offering a new view does not change the applied history until the runner confirms it.
    Connection::open(fixture.reader.store.as_ref().unwrap())
        .unwrap()
        .execute_batch(
            "UPDATE sessions SET state = json_set(state,
                 '$.unconfirmed', json_array(json_object('before', json_object('baseline', json_extract(state, '$.baseline')))),
                 '$.baseline.summary_items', json('[]'), '$.baseline.printed_stretches', json('[]'))",
        )
        .unwrap();
    assert_eq!(fixture.read("context.summaries", params()), folded);
    let mut pending = params();
    pending["newest"] = json!(3);
    assert_eq!(fixture.read("context.summaries", pending), newest);
}

/// A switch to another harness can leave two summaries on the same messages:
/// both on one it made of two, or both on the two it made of that one again.
/// The one a printed stretch replaces is not the other.
#[test]
fn newest_summaries_keep_one_that_shares_its_messages_with_a_printed_stretch() {
    for (start, end) in [(20, 20), (12, 13)] {
        let fixture = Fixture::new();
        let conn = crate::sqlite_checkpoint::open_context(
            fixture.reader.context.as_ref().unwrap(),
            Default::default(),
        )
        .unwrap();
        conn.execute("DELETE FROM compartments", []).unwrap();
        for (sequence, start, end) in [(1, 1, start - 1), (2, start, end), (3, start, end)] {
            conn.execute(
                "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
                 VALUES('plugin','opencode',?1,?2,?3,?4,'text','text',0)",
                params![sequence, start, end, format!("Summary {sequence}")],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO history_stretches(session_id,harness,stretch_index,first_sequence,last_sequence,first_message,last_message,members,input_tokens,input_fingerprint,created_at)
             VALUES('plugin','opencode',1,1,2,1,?1,2,10,'input',0)",
            [end],
        )
        .unwrap();
        let baseline = head::Baseline {
            printed_stretches: vec![crate::summary::stretch::print::PrintedStretch {
                stretch_index: 1,
                first_message: 1,
                last_message: end,
                level: 1,
                tokens: 10,
            }]
            .into(),
            ..Default::default()
        };
        crate::store::Store::open(fixture.reader.store.as_ref().unwrap())
            .unwrap()
            .save(
                &SessionRef::new("test", "opencode", "plugin"),
                &crate::store::Durable {
                    baseline: Some(Arc::new(baseline)),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut newest = params();
        newest["newest"] = json!(5);
        let answer = fixture.read("context.summaries", newest);
        let shown: Vec<_> = answer["summaries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|summary| summary["id"].as_str().unwrap())
            .collect();
        assert_eq!(shown, ["3"], "{start}-{end}");
    }
}

#[test]
#[ignore = "manual read-cost measurement"]
fn folded_summary_read_cost() {
    let fixture = Fixture::new();
    let mut db = crate::sqlite_checkpoint::open_context(
        fixture.reader.context.as_ref().unwrap(),
        Default::default(),
    )
    .unwrap();
    for count in [250, 1000, 4000] {
        let tx = db.transaction().unwrap();
        tx.execute("DELETE FROM compartments", []).unwrap();
        let detail = "The engineer reviewed the parser and wrote a regression test. ".repeat(8);
        for sequence in 0..count {
            tx.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,p1,p2,p3,p4,importance,created_at) VALUES('plugin','opencode',?1,?2,?3,?4,?5,?5,'short fact','anchor fact','tiny fact',50,0)", params![sequence, sequence*10+1,sequence*10+10,format!("Summary {sequence}"),detail]).unwrap();
        }
        tx.commit().unwrap();
        let start = std::time::Instant::now();
        let mut shown = 0;
        for _ in 0..10 {
            shown = fixture.read("context.summaries", params())["summaries"]
                .as_array()
                .unwrap()
                .len();
        }
        println!(
            "summaries={count} shown={shown} per_read={:?}",
            start.elapsed() / 10
        );
    }
}

#[test]
fn context_read_unknown_session_precedes_any_other_store_or_content_read() {
    let mut fixture = Fixture::new();
    fixture.reader.store = Some(fixture._dir.path().join("does-not-exist.db"));
    let conn = crate::sqlite_checkpoint::open_context(
        fixture.reader.context.as_ref().unwrap(),
        Default::default(),
    )
    .unwrap();
    conn.execute_batch("DROP TABLE memories; DROP TABLE compartments;")
        .unwrap();
    // Only these two read context.db; context.recent asks the session's
    // worker, which a reader alone does not have.
    for method in ["context.memories", "context.summaries"] {
        let mut p = params();
        p["session"]["session"] = json!("unknown");
        if method == "context.summaries" {
            p.as_object_mut().unwrap().remove("purpose");
        }
        assert_eq!(
            fixture.reader.read(&request(method, p)).unwrap_err().code,
            "unknown_session"
        );
    }
}

#[test]
fn context_read_front_and_projectless_sessions_receive_no_memories() {
    let fixture = Fixture::new();
    let mut p = params();
    p["purpose"] = json!("front");
    assert_eq!(
        fixture.read("context.memories", p.clone())["memories"],
        json!([])
    );
    p["purpose"] = json!("bias");
    p["session"] = json!({"harness":"pi","session":"empty"});
    assert_eq!(
        fixture.read("context.memories", p.clone())["memories"],
        json!([])
    );
    assert_eq!(fixture.read("context.summaries", p)["summaries"], json!([]));
}

#[test]
fn context_read_memories_reuse_head_selection_including_the_sessions_workspace() {
    let fixture = Fixture::new();
    let mut p = params();
    p["budget_tokens"] = json!(100);
    let answer = fixture.read("context.memories", p);
    let items = answer["memories"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [3, 2]
    );
    // No item names a project: a workspace memory holds for every project
    // in the workspace.
    assert!(items.iter().all(|item| item.get("project").is_none()));
    assert_eq!(items[0]["text"], "Lin maintains the reader");
    assert_eq!(items[1]["category"], "PROJECT_RULES");
    assert_eq!(
        items[0]["tokens"],
        mc_tokenizer::estimate_tokens("Lin maintains the reader")
    );
    assert_eq!(answer["token_family"], "mc-estimator");
    assert_eq!(answer["exact"], false);
    let (snapshot, _) = fixture
        .reader
        .snapshot("opencode", "plugin", Some("bias"), None)
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let inputs = head::Inputs {
        counter: Counter::for_model(None),
        summaries: &[],
        docs: "",
        rows: &snapshot.memories,
        classes: &crate::head_memories::classes_for(None),
        categories: crate::memory_categories::Categories::bundled(),
        guide_at: None,
        now_ms: now,
        gone: &[],
        history_budget_tokens: 0,
        history_local_budget_tokens: 0,
        memory_budget_tokens: 100,
        profile_budget_tokens: 0,
    };
    let mut head_ids = head::fold(&inputs, None).shown_ids();
    head_ids.sort();
    let mut service_ids = items
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect::<Vec<_>>();
    service_ids.sort();
    assert_eq!(service_ids, head_ids);
}

#[test]
fn context_read_plugin_summaries_use_the_folds_forms_newest_first() {
    // The fixture's window is unknown, so the fold renders against the
    // fallback history budget, in which these twelve summaries all fit in
    // full (the decay curve used to shorten the older ones here).
    let fixture = Fixture::new();
    let answer = fixture.read("context.summaries", params());
    let items = answer["summaries"].as_array().unwrap();
    assert_eq!(items.len(), 12);
    assert_eq!(items[0]["id"], "11");
    assert_eq!(items[0]["start"], 111);
    assert_eq!(items[0]["end"], 120);
    assert_eq!(items[0]["title"], "Summary 11");
    assert!(items[0]["text"].as_str().unwrap().contains("verbose fact"));
    assert!(items[11]["text"].as_str().unwrap().contains("verbose fact"));
    assert_eq!(
        items[0]["tokens"],
        mc_tokenizer::estimate_tokens(items[0]["text"].as_str().unwrap())
    );
    let (snapshot, _) = fixture
        .reader
        .snapshot("opencode", "plugin", None, None)
        .unwrap();
    let rendered =
        render::render_stored_compartments(&snapshot.summaries, 0.0, mc_tokenizer::estimate_tokens);
    assert!(items
        .iter()
        .all(|item| rendered.contains(item["text"].as_str().unwrap())));
}

#[test]
fn context_read_summaries_stop_at_the_first_item_that_does_not_fit() {
    let fixture = Fixture::new();
    let conn = crate::sqlite_checkpoint::open_context(
        fixture.reader.context.as_ref().unwrap(),
        Default::default(),
    )
    .unwrap();
    conn.execute_batch("DELETE FROM compartments WHERE sequence > 2;")
        .unwrap();
    conn.execute(
        "UPDATE compartments SET p1=?1 WHERE sequence=1",
        ["large fact ".repeat(500)],
    )
    .unwrap();
    let full = fixture.read("context.summaries", params());
    let newest = full["summaries"][0]["tokens"].as_u64().unwrap();
    let oldest = full["summaries"][2]["tokens"].as_u64().unwrap();
    let mut p = params();
    p["budget_tokens"] = json!(newest + oldest);
    let answer = fixture.read("context.summaries", p.clone());
    assert_eq!(answer["summaries"].as_array().unwrap().len(), 1);
    assert_eq!(answer["summaries"][0], full["summaries"][0]);
    p["budget_tokens"] = json!(newest);
    assert_eq!(
        fixture.read("context.summaries", p.clone())["summaries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    p["budget_tokens"] = json!(newest - 1);
    assert_eq!(fixture.read("context.summaries", p)["summaries"], json!([]));
}

#[test]
fn context_read_newest_summaries_are_the_newest_with_content_at_tier_one() {
    let fixture = Fixture::new();
    let conn = crate::sqlite_checkpoint::open_context(
        fixture.reader.context.as_ref().unwrap(),
        Default::default(),
    )
    .unwrap();
    // A row with no content only advances coverage, and the head skips it.
    conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,importance,created_at) VALUES('plugin','opencode',12,121,130,'','',50,0)", []).unwrap();
    let stored = ContextDb::read_compartments(&conn, "opencode", "plugin").unwrap();
    assert_eq!(stored.len(), 13);
    let mut p = params();
    p["newest"] = json!(3);
    let answer = fixture.read("context.summaries", p.clone());
    let items = answer["summaries"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|item| item["id"].clone())
            .collect::<Vec<_>>(),
        [json!("11"), json!("10"), json!("9")]
    );
    for item in items {
        let summary = stored
            .iter()
            .find(|s| item["id"].as_str().and_then(|id| id.parse().ok()) == Some(s.sequence))
            .unwrap();
        let text =
            render::render_compartment_at_tier(&render::DecayRenderCompartment::from(summary), 1);
        assert!(text.contains("verbose fact"));
        assert_eq!(item["text"], text);
        assert_eq!(item["start"], summary.start_message);
        assert_eq!(item["end"], summary.end_message);
        assert_eq!(item["title"], summary.title);
        assert_eq!(item["tokens"], mc_tokenizer::estimate_tokens(&text));
    }
    // The folded reply shows the newest summary at tier 1 too.
    let folded = fixture.read("context.summaries", params());
    assert_eq!(folded["summaries"][0], items[0]);
    assert_eq!(answer["token_family"], folded["token_family"]);
    // More than the session has: every summary with content.
    p["newest"] = json!(16);
    assert_eq!(
        fixture.read("context.summaries", p.clone())["summaries"]
            .as_array()
            .unwrap()
            .len(),
        12
    );
    // The budget stops before the first summary that does not fit.
    p["newest"] = json!(3);
    p["budget_tokens"] =
        json!(items[0]["tokens"].as_u64().unwrap() + items[1]["tokens"].as_u64().unwrap());
    assert_eq!(
        fixture.read("context.summaries", p)["summaries"],
        json!([items[0], items[1]])
    );
}

#[test]
fn context_read_newest_is_an_integer_from_1_to_16_on_summaries_only() {
    for newest in [
        json!(0),
        json!(17),
        json!(-1),
        json!(1.5),
        json!("3"),
        json!(true),
        Value::Null,
    ] {
        let mut p = params();
        p.as_object_mut().unwrap().remove("purpose");
        p["newest"] = newest;
        let error = reader().read(&request("context.summaries", p)).unwrap_err();
        assert_eq!(error.code, "invalid_params");
        assert_eq!(error.detail.unwrap()["field"], "newest");
    }
    let mut p = params();
    p["newest"] = json!(3);
    let error = reader().read(&request("context.memories", p)).unwrap_err();
    assert_eq!(error.detail.unwrap()["field"], "unknown_field");
}

#[test]
fn context_read_uses_the_recorded_plugin_model_and_never_writes() {
    let fixture = Fixture::new();
    let path = fixture.reader.context.as_ref().unwrap();
    let conn = crate::sqlite_checkpoint::open_context(path, Default::default()).unwrap();
    conn.execute("UPDATE session_meta SET last_observed_model_key='anthropic/claude-opus-5-5', detected_context_limit=100000 WHERE session_id='plugin'", []).unwrap();
    drop(conn);
    let before = std::fs::read(path).unwrap();
    let answer = fixture.read("context.memories", params());
    assert_eq!(answer["exact"], true);
    assert_eq!(answer["token_family"], "ClaudeV5");
    for item in answer["memories"].as_array().unwrap() {
        let text = item["text"].as_str().unwrap();
        assert_eq!(
            item["tokens"],
            cortexkit_tokens::count(cortexkit_tokens::Family::ClaudeV5, text).unwrap()
        );
    }
    fixture.read("context.summaries", params());
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert!(open(path)
        .unwrap()
        .execute("DELETE FROM memories", [])
        .is_err());
}

#[test]
fn context_read_plugin_project_identity_is_not_a_configuration_directory() {
    let fixture = Fixture::new();
    let conn = crate::sqlite_checkpoint::open_context(
        fixture.reader.context.as_ref().unwrap(),
        Default::default(),
    )
    .unwrap();
    conn.execute("UPDATE session_projects SET project_path='git:identity-not-a-directory' WHERE session_id='plugin'", []).unwrap();
    let (snapshot, _) = fixture
        .reader
        .snapshot("opencode", "plugin", None, None)
        .unwrap();
    assert_eq!(snapshot.project.unwrap().id, "git:identity-not-a-directory");
    // Only this value is passed to configuration resolution, which opens project files.
    assert_eq!(snapshot.config_root, None);
}

#[tokio::test]
async fn context_read_held_runner_head_uses_its_live_project_and_persisted_conditions() {
    use crate::store::{Durable, Store};
    use crate::transport::SubcRunnerClient;
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    let fixture = Fixture::new();
    let path = fixture.reader.context.as_ref().unwrap();
    let db = ContextDb::open(path).unwrap();
    db.with_connection(|conn| conn.execute_batch("INSERT INTO session_meta(session_id,harness) VALUES('held','opencode2'); INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,p1,p2,p3,p4,importance,created_at) VALUES('held','opencode2',0,1,10,'Held summary','flat','held fact','short','anchor','tiny',50,0);").unwrap());
    let key = SessionRef::new("runner", "opencode2", "held");
    let store = Store::open(&fixture._dir.path().join("sessions.db")).unwrap();
    store.keep_memory_context(
        &key,
        crate::memory_profile::visibility_tests::coding_context(),
    );
    let setup = SetupRequest::new(
        crate::catalog::Preset::Worker.as_str(),
        ModelRef::new("anthropic", "claude-opus-5-5"),
        100000,
        1000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        Vec::new(),
        1,
    );
    let conditions = Conditions::new(
        setup.model.clone(),
        setup.context_window,
        setup.output_reserve,
        setup.rules.clone(),
    );
    store
        .save(
            &key,
            &Durable {
                compaction: Some((crate::preset::Features::NONE, conditions)),
                ..Durable::default()
            },
        )
        .unwrap();
    let module = crate::module::Module::new(
        SubcRunnerClient::new(
            fixture._dir.path().join("unused-connection"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
        crate::pass::Settings::default(),
        Some(db),
        Some(store),
    );
    // Held in sessions.db but not set up since this module started: its project
    // is unknown, so memories answer "try later" rather than an empty list.
    let mut p = params();
    p["session"] = json!({"harness":"opencode2","session":"held"});
    let pending = module
        .context_read()
        .read(&request("context.memories", p.clone()))
        .await
        .unwrap_err();
    assert_eq!(pending.code, "project_pending");
    assert_eq!(pending.detail.as_ref().unwrap()["class"], "transient");
    // Summaries need no project and answer at once.
    let mut summaries = p.clone();
    summaries.as_object_mut().unwrap().remove("purpose");
    assert!(module
        .context_read()
        .read(&request("context.summaries", summaries))
        .await
        .is_ok());
    module
        .setup(
            crate::route::Route {
                session: key,
                project: Some(Project {
                    id: "own".into(),
                    root: fixture._dir.path().to_string_lossy().into(),
                }),
                workdir: None,
                paying_agent: None,
                chat_scope: None,
                agent_id: None,
            },
            setup,
        )
        .unwrap();
    let answer = module
        .context_read()
        .read(&request("context.memories", p.clone()))
        .await
        .unwrap();
    assert!(!answer["memories"].as_array().unwrap().is_empty());
    assert_eq!(answer["exact"], true);
    p.as_object_mut().unwrap().remove("purpose");
    let answer = module
        .context_read()
        .read(&request("context.summaries", p))
        .await
        .unwrap();
    assert_eq!(answer["summaries"][0]["title"], "Held summary");
    assert!(answer["summaries"][0]["text"]
        .as_str()
        .unwrap()
        .contains("held fact"));
}

#[test]
#[ignore = "release-profile read-transaction hold measurement"]
fn context_read_werni_sized_read_holds_stay_under_250_ms() {
    let mut fixture = Fixture::new();
    let store_path = fixture._dir.path().join("sessions.db");
    let store = crate::store::Store::open(&store_path).unwrap();
    store
        .save(
            &SessionRef::new("runner", "opencode", "plugin"),
            &crate::store::Durable::default(),
        )
        .unwrap();
    drop(store);
    fixture.reader.store = Some(store_path);
    let mut conn = crate::sqlite_checkpoint::open_context(
        fixture.reader.context.as_ref().unwrap(),
        Default::default(),
    )
    .unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute_batch("DELETE FROM memories; DELETE FROM compartments;")
        .unwrap();
    for id in 1..=1300 {
        tx.execute("INSERT INTO memories(id,level, owner_id,category, origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at) VALUES(?1,'project', 'own','swe:project-rules', 'PROJECT_RULES',?2,?3,80,1,1,1,1)", params![id,format!("Parser rule {id}: validate the versioned input. {}", "Keep diagnostics stable across releases. ".repeat(6)),format!("measurement-{id}")]).unwrap();
    }
    for sequence in 0..93 {
        let start = sequence * 9000 / 93 + 1;
        let end = (sequence + 1) * 9000 / 93;
        let text = format!(
            "History {sequence}: {}",
            "We validated the input and kept the diagnostic contract. ".repeat(16)
        );
        tx.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,p1,p2,p3,p4,importance,created_at) VALUES('plugin','opencode',?1,?2,?3,?4,?5,?5,?5,?5,?5,50,1)",params![sequence,start,end,format!("History {sequence}"),text]).unwrap();
    }
    for n in 1..=9000 {
        let mid = format!("msg{n:05}");
        let text = format!(
            "Historical message {n}: {}",
            "Investigate parser validation and maintain stable release diagnostics. ".repeat(8)
        );
        tx.execute("INSERT INTO message_history_source(session_id,message_id,message_ordinal,source_version,normalized_content_hash,role,harness,updated_at) VALUES('plugin',?1,?2,'seed',?3,'user','opencode',1)", params![mid,n,format!("message-{n}")]).unwrap();
        tx.execute("INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content) VALUES('plugin',?1,?2,'user',?3)",params![n,mid,text]).unwrap();
        tx.execute("INSERT INTO tags(session_id,message_id,type,tag_number,harness) VALUES('plugin',?1,'message',?2,'opencode')",params![mid,n]).unwrap();
    }
    tx.commit().unwrap();
    for (table, count) in [
        ("message_history_source", 9000),
        ("memories", 1300),
        ("compartments", 93),
    ] {
        assert_eq!(
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            count
        );
    }
    for (op, purpose) in [
        ("context.memories", Some("bias")),
        ("context.summaries", None),
    ] {
        let mut max = Duration::ZERO;
        for _ in 0..10 {
            let (snapshot, hold) = fixture
                .reader
                .snapshot("opencode", "plugin", purpose, None)
                .unwrap();
            assert_eq!(
                if purpose.is_some() {
                    snapshot.memories.len()
                } else {
                    snapshot.summaries.len()
                },
                if purpose.is_some() { 1300 } else { 93 }
            );
            max = max.max(hold);
        }
        eprintln!("{op}: 10 read transactions, max hold {:.3} ms (9000 messages, 93 summaries, 1300 memories)", max.as_secs_f64()*1000.0);
        assert!(max < Duration::from_millis(250), "{op}: {max:?}");
    }
}
