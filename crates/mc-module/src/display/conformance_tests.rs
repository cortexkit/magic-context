use super::*;

use cortexkit_role_compaction::{
    notice::Conditions,
    part::{Part, PartBody, ToolPart, ToolStatus},
    read::{Entry, Head, ReadPage, Role},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::ModelRef,
};
use cortexkit_role_tool_display::schema::{validate_detail, validate_record};
use cortexkit_role_tool_provider::views::{ViewEntry, ViewManifest, ViewsReply};
use rusqlite::{params, Connection};

use crate::{catalog, config::Config, tool_views::ToolView};

#[path = "cut_tests.rs"]
mod cuts;
#[path = "sample_tests.rs"]
mod samples;
#[path = "scope_tests.rs"]
mod scope;
#[path = "search_dispatch_tests.rs"]
mod search_dispatch;

fn tool_input(name: &str, input: Value, call_key: &str, pin: &str) -> Vec<u8> {
    serde_json::to_vec(&pinned(name, input, Some(call_key), pin)).unwrap()
}

fn result(frame: &subc_protocol::Frame) -> Value {
    assert_eq!(frame.header.ty, FrameType::Response, "{frame:?}");
    serde_json::from_slice(&frame.body).unwrap()
}

fn text(reply: &Value) -> &str {
    reply["content"][0]["text"].as_str().unwrap()
}

fn assert_reply(reply: &Value, expected: &str, is_error: bool) {
    let mut body = json!({"content":[{"type":"text","text":expected}]});
    if is_error {
        body["isError"] = json!(true);
    }
    assert_eq!(reply, &body);
}

fn assert_record(tool: ToolView, actual: &Value, expected: Value) {
    validate_record(actual.as_object().unwrap(), &tool.record_schema()).unwrap();
    let mut fields = actual.as_object().unwrap().clone();
    assert!(fields.remove("durationMs").unwrap().as_u64().is_some());
    assert_eq!(Value::Object(fields), expected);
}

fn summary(manifest: &ViewManifest, record: &Value) -> String {
    let summary = manifest.summary.as_ref().unwrap();
    summary.validate_for(&manifest.record_schema).unwrap();
    assert!(summary.cases.iter().all(|case| {
        let value = serde_json::to_value(case).unwrap();
        ["same", "one", "many", "what"]
            .iter()
            .all(|field| value.get(field).is_none())
    }));
    summary
        .cases
        .iter()
        .find(|case| {
            case.when
                .as_ref()
                .is_none_or(|when| record[&when.field] == when.is)
        })
        .unwrap()
        .verb
        .clone()
}

async fn discover(harness: &mut ModuleHarness, route: RouteHandle, pins: &[String]) -> ViewsReply {
    let frame = request(harness, route, named(TOOL_VIEWS, json!({"pins":pins}))).await;
    serde_json::from_value(result(&frame)).unwrap()
}

fn manifest<'a>(views: &'a ViewsReply, pin: &str) -> &'a ViewManifest {
    let ViewEntry::Manifest(view) = &views.views[pin] else {
        panic!("expected a view for {pin}");
    };
    assert!(view.check_pin(pin).unwrap());
    view.record_schema.validate().unwrap();
    view
}

async fn direct(harness: &mut ModuleHarness) -> RouteHandle {
    harness
        .bind_route(own(route(41, RUNNER, HOST, CHAT, true), 1))
        .await
}

async fn project_direct(harness: &mut ModuleHarness, dir: &tempfile::TempDir) -> RouteHandle {
    let bind = own(route(41, RUNNER, HOST, CHAT, true), 1).with_scope(
        ScopeStamp::new(
            principal("fixture-owner"),
            "fixture-scope",
            1,
            ScopeKind::Head,
        )
        .with_project_id(Some(PROJECT.into()))
        .with_workdir(Some(dir.path().to_str().unwrap().into())),
    );
    harness.bind_route(bind).await
}

async fn load_project_for_tools(harness: &mut ModuleHarness, route: RouteHandle) {
    let response = request(
        harness,
        route,
        named("ctx_memory", json!({"action":"list"})),
    )
    .await;
    assert!(text(&result(&response)).starts_with("Memories at project level"));
}

async fn reader(harness: &mut ModuleHarness) -> RouteHandle {
    harness
        .bind_route(own(
            route(38, SERVER, MODULE_LEVEL_HARNESS, "view-read", true),
            SPAWN,
        ))
        .await
}

async fn view_read(
    harness: &mut ModuleHarness,
    reader: RouteHandle,
    events: &mut mpsc::UnboundedReceiver<Event>,
    op: &str,
    call_key: &str,
    ids: &[&str],
) -> Value {
    let args = serde_json::to_value(ViewReadRequest::new(
        ViewReadCall::new(principal(RUNNER), CHAT, call_key),
        ids.iter().map(|id| (*id).into()).collect(),
    ))
    .unwrap();
    let correlation = harness.send_request(reader, named(op, args)).await;
    for _ in 0..2 {
        catalog(events, vec![provider(SERVER, SPAWN)]).await;
    }
    result(&harness.read_reply(reader, correlation).await)
}

fn entry(ordinal: u64, body: PartBody) -> Entry {
    Entry::new(
        ordinal,
        format!("fixture-message-{ordinal}"),
        Role::Assistant,
        0,
        vec![Part::new("fixture-part", body).with_tag(ordinal)],
    )
}

fn words(ordinal: u64, text: impl Into<String>) -> Entry {
    entry(
        ordinal,
        PartBody::Text {
            text: text.into().into(),
        },
    )
}

fn provider_rules() -> ProviderRules {
    ProviderRules::new(SignedParts::None, EditCost::Suffix)
}

fn history(client: &mut SubcRunnerClient, key: &SessionRef) {
    let entries = vec![
        words(1, " "),
        words(2, "History still available."),
        entry(
            3,
            PartBody::Tool(ToolPart::new(
                "fixture-self",
                "ctx_reduce",
                json!({}),
                ToolStatus::Completed,
            )),
        ),
    ];
    client.test_runner_entries = Some((key.clone(), ReadPage::new(entries, Head::new())));
}

fn memory(conn: &Connection, id: i64, owner: &str, content: &str, revision: i64) {
    conn.execute(
        "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
            first_seen_at,created_at,updated_at,last_seen_at,source_type,importance,revision)
         VALUES (?1,'project',?2,'swe:constraints','CONSTRAINTS',?3,?4,1,1,1,1,'historian',72,?5)",
        params![
            id,
            owner,
            content,
            crate::memory_writes::normalized_hash(content),
            revision
        ],
    )
    .unwrap();
}

fn files_config(dir: &std::path::Path, value: Value) -> Config {
    let path = dir.join("user.jsonc");
    std::fs::write(&path, value.to_string()).unwrap();
    Config::Files(crate::config::Loader::with_user_path(path))
}

#[tokio::test]
async fn catalog_negotiated_direct_call_reaches_the_display() {
    use cortexkit_role_tool_provider::catalog::{session_capabilities::CALL_KEY, CatalogAnswer};

    let Fixture {
        _dir,
        handler,
        mut events,
        note_id,
    } = Fixture::new();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let route = project_direct(&mut harness, &_dir).await;
    let args = json!({"preset":catalog::Preset::Head.as_str(),"params":{"compacting":true}});
    let catalog: CatalogAnswer = serde_json::from_value(result(
        &request(
            &mut harness,
            route,
            named(cortexkit_role_tool_provider::ops::TOOL_CATALOG, args),
        )
        .await,
    ))
    .unwrap();
    let note = catalog.tools.iter().find(|t| t.name == "ctx_note").unwrap();
    let pin = note.schema_pin().encode().unwrap();
    // Model Runner sends this field only if the catalog requested it when the run started.
    let key = catalog.declares(CALL_KEY).then_some("catalog-note");
    let input = json!({"action":"read","content":"","note_ids":[]});
    let call = pinned(&note.name, input, key, &pin);
    let reply = request(&mut harness, route, serde_json::to_vec(&call).unwrap()).await;
    assert!(text(&result(&reply)).contains("A current session note."));
    let key =
        key.expect("the note succeeded, but Model Runner had no declaration to send a call key");
    let body = record(&mut events, key, &pin).await;
    assert_eq!(body["readIds"], note_id);
    let detail = write(&mut events, key, &pin, "detail").await;
    assert_eq!(detail["items"][0]["id"], note_id);
    harness.shutdown().await;
}

#[tokio::test]
async fn keeper_merge_acceptance_names_only_the_printed_source_at_the_wire_boundary() {
    use crate::dreamer::tasks::keeper::proposals::accept_call;

    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |db, _, _, _| {
            db.with_connection(|conn| {
                memory(conn, 1, PROJECT, "Source history.", 11);
                memory(conn, 2, PROJECT, "Survivor history.", 23);
                memory(conn, 90, "other-project", "Outside the chat scope.", 3);
                conn.execute(
                    "INSERT INTO keeper_memory_state(memory_id,project_id,next_look_date,interval_days,
                         last_verdict,last_confidence,last_revision,watched_files_json)
                     VALUES (1,?1,'2026-12-24',14,'merge',89,11,'[]')",
                    [PROJECT],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO keeper_proposals(proposal_id,project_id,memory_id,memory_revision,
                         survivor_id,survivor_revision,verdict_kind,payload_json,evidence_json,watched_files_json)
                     VALUES (10001,?1,1,11,2,23,'merge',?2,?3,'[]')",
                    params![
                        PROJECT,
                        r#"{"id":1,"verdict":"merge","into":2,"confidence":89,"note":"Judged."}"#,
                        r#"{"proof":"file","evidence":[{"ref":"main/proof.txt"}]}"#,
                    ],
                )
                .unwrap();
            });
        },
        history,
        |root| {
            files_config(
                root,
                json!({"dreamer":{"tasks":{"keeper":{"projects":[PROJECT]}}}}),
            )
        },
    );
    let db = ContextDb::open(&_dir.path().join("context.db")).unwrap();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = project_direct(&mut harness, &_dir).await;
    let pin = pin("ctx_memory", false);
    let call = accept_call(1, 10001);
    assert_eq!(call["ids"], json!([1, 10001]));
    let reply = result(
        &request(
            &mut harness,
            direct,
            tool_input("ctx_memory", call, "accept-merge", &pin),
        )
        .await,
    );
    assert_reply(&reply, "Accepted proposal 10001 for memory [ID: 1].", false);

    let body = record(&mut events, "accept-merge", &pin).await;
    assert_record(
        ToolView::Memory,
        &body,
        json!({"outcome":"success","action":"accept",
        "effect":"applied","count":2,"ids":"1","categories":"swe:constraints","levels":"project"}),
    );
    let detail = write(&mut events, "accept-merge", &pin, "detail").await;
    validate_detail(detail.as_object().unwrap()).unwrap();
    assert_eq!(
        detail,
        json!({"items":[{"id":"1","facts":{"category":"swe:constraints","level":"project"}}]})
    );
    db.with_connection(|conn| {
        let source = crate::memory_writes::get_memory(conn, 1).unwrap().unwrap();
        let survivor = crate::memory_writes::get_memory(conn, 2).unwrap().unwrap();
        assert_eq!(source.superseded_by_memory_id, Some(2));
        assert_eq!(survivor.content, "Survivor history.");
        assert_ne!(source.revision, 11);
        assert_ne!(survivor.revision, 23);
    });

    let reader = reader(&mut harness).await;
    let page = view_read(
        &mut harness,
        reader,
        &mut events,
        "view.memories",
        "accept-merge",
        &["90", "10001"],
    )
    .await;
    assert_eq!(
        page,
        json!({"items":[{"id":"90","found":false},{"id":"10001","found":false}]})
    );
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn context_dispatch_preserves_replies_and_separates_partial_noop_error_and_absent_history() {
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |_, _, _, durable| {
            let preset = catalog::Preset::Worker.as_str();
            durable.preset = Some(preset.into());
            durable.compaction = Some((
                crate::preset::features(preset).unwrap(),
                Conditions::new(
                    ModelRef::new("fixture", "model"),
                    100_000,
                    1_000,
                    provider_rules(),
                ),
            ));
        },
        history,
        |_| crate::pass::Settings::default().into(),
    );
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = direct(&mut harness).await;
    let reduce = pin("ctx_reduce", false);
    let keep = pin("ctx_keep", false);
    let expand = pin("ctx_expand", false);
    let views = discover(
        &mut harness,
        direct,
        &[reduce.clone(), keep.clone(), expand.clone()],
    )
    .await;
    for (key, drop, expected_text, fields, verb) in [
        ("partial", "1-3", "1 tag stamped. Skipped: §1§ is provider framing, nothing to reclaim.",
         json!({"outcome":"partial","action":"drop","effect":"applied","count":1,"ranges":"2","selfCount":1,"skipped":1,"skipReasons":"provider_framing"}), "Stamped items"),
        ("noop", "2", "1 tag stamped.",
         json!({"outcome":"success","action":"drop","effect":"noop","count":1,"ranges":"2"}), "Made no change"),
        ("error", "", "Error: 'drop' must be provided as a string of tag numbers, for example {\"drop\": \"3-5,8\"}.",
         json!({"outcome":"error","effect":"none"}), "Requested stamping"),
    ] {
        let reply = result(&request(&mut harness, direct, tool_input("ctx_reduce", json!({"drop":drop}), key, &reduce)).await);
        assert_reply(&reply, expected_text, false);
        let body = record(&mut events, key, &reduce).await;
        assert_record(ToolView::Reduce, &body, fields);
        assert_eq!(summary(manifest(&views, &reduce), &body), verb);
        if key == "partial" {
            let detail = write(&mut events, key, &reduce, "detail").await;
            assert_eq!(detail["skipped"], json!([{"range":"1","reason":"provider_framing"}]));
        }
    }

    let input = json!({"tags":"99","note":"Continue the next synthetic example."});
    let reply = result(
        &request(
            &mut harness,
            direct,
            tool_input("ctx_keep", input, "keep-empty", &keep),
        )
        .await,
    );
    assert_reply(&reply, "Keeping only your task and the newest items. Messages from the person also stay. Everything else before this call is removed before your next step. Not found: §99§.", false);
    let body = record(&mut events, "keep-empty", &keep).await;
    assert_record(
        ToolView::Keep,
        &body,
        json!({"outcome":"success","action":"keep","effect":"applied","notFound":1}),
    );
    let detail = write(&mut events, "keep-empty", &keep, "detail").await;
    assert_eq!(detail["notFound"], json!(["99"]));

    let input = json!({"message":99});
    let expected = request(&mut harness, direct, named("ctx_expand", input.clone())).await;
    assert_reply(&result(&expected), "No message at ordinal 99 in this session's stored history — it was deleted (session prune/revert) or the ordinal is wrong, so it can't be recovered. Re-run the tool if you still need the data.", false);
    let reply = request(
        &mut harness,
        direct,
        tool_input("ctx_expand", input, "history-missing", &expand),
    )
    .await;
    assert_eq!(reply.body, expected.body);
    let body = record(&mut events, "history-missing", &expand).await;
    assert_record(
        ToolView::Expand,
        &body,
        json!({"outcome":"success","effect":"none","fromMessage":99,"toMessage":99,"offset":0}),
    );
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn search_sends_only_the_returned_excerpt_never_even_an_ordinary_query() {
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |db, _, _, _| db.with_connection(|conn| memory(conn, 1, PROJECT, "Un café à côté.", 1)),
        history,
        |_| crate::pass::Settings::default().into(),
    );
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = project_direct(&mut harness, &_dir).await;
    let pin = pin("ctx_search", false);
    let mut advertised = DisplayLimits::new(4096, 4096, 0, 0);
    advertised.start = true;
    for (key, query, shown) in [
        ("words", "café", 1),
        ("lookup", "1", 1),
        ("unsafe", "\u{001b}[31mNo fixture matches", 0),
        ("ordinary", "A quiet synthetic afternoon", 0),
    ] {
        let input = json!({"query":query,"sources":["memory"]});
        let baseline = request(&mut harness, direct, named("ctx_search", input.clone())).await;
        let reply = request(
            &mut harness,
            direct,
            tool_input("ctx_search", input, key, &pin),
        )
        .await;
        assert_eq!(reply.body, baseline.body);
        assert!(
            describe(&mut events)
                .await
                .respond(Some(json!({"tool_display":advertised})))
                .await
        );
        let body = write(&mut events, key, &pin, "record").await;
        let mut expected = json!({"outcome":"success","action":"ctx_search","effect":"none","shown":shown,"total":shown});
        if shown == 1 {
            expected["count"] = json!(1);
        }
        assert_record(ToolView::Search, &body, expected);
        if shown != 0 {
            let detail = write(&mut events, key, &pin, "detail").await;
            validate_detail(detail.as_object().unwrap()).unwrap();
            assert_eq!(detail["hits"][0]["locator"]["id"], "1");
            let lines = &detail["groups"][0]["lines"];
            let expected = if key == "words" {
                json!([{"text":"Un café à côté.","how":"words","spans":[{"start":3,"end":8}]}])
            } else {
                json!([{"text":"Un café à côté."}])
            };
            assert_eq!(lines, &expected);
            assert!(text(&result(&reply))
                .lines()
                .any(|line| line == "Un café à côté."));
        }
    }
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn bad_pins_refuse_before_mutation_and_archive_omits_the_reason() {
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |db, _, _, _| {
            db.with_connection(|conn| {
                memory(conn, 1, PROJECT, "A synthetic archive candidate.", 11)
            })
        },
        history,
        |_| crate::pass::Settings::default().into(),
    );
    let db = ContextDb::open(&_dir.path().join("context.db")).unwrap();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = project_direct(&mut harness, &_dir).await;
    let input = json!({"action":"archive","ids":[1],"reason":"This example is no longer needed."});
    let changed = SchemaPin::new("ctx_memory", "a".repeat(64), 1)
        .encode()
        .unwrap();
    let reply = request(
        &mut harness,
        direct,
        tool_input("ctx_memory", input.clone(), "wrong-digest", &changed),
    )
    .await;
    error(reply, "tool_schema_changed");
    db.with_connection(|conn| {
        assert_eq!(
            crate::memory_writes::get_memory(conn, 1)
                .unwrap()
                .unwrap()
                .revision,
            11
        );
    });
    let pin = pin("ctx_memory", false);
    let reply = result(
        &request(
            &mut harness,
            direct,
            tool_input("ctx_memory", input, "archive", &pin),
        )
        .await,
    );
    assert_reply(
        &reply,
        "Archived memory [ID: 1] (This example is no longer needed.).",
        false,
    );
    let body = record(&mut events, "archive", &pin).await;
    assert_eq!(body["action"], "archive");
    assert_eq!(body["outcome"], "success");
    assert_eq!(body["ids"], "1");
    assert!(body.get("archiveReason").is_none());
    assert!(body.get("label").is_none());
    let detail = write(&mut events, "archive", &pin, "detail").await;
    assert!(!detail
        .to_string()
        .contains("This example is no longer needed."));
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[test]
fn meaning_only_projection_uses_the_ranked_reply_and_excludes_already_visible_hits() {
    use crate::search::{
        messages::Coverage, prepare, render_observed, render_reply, sources::Semantic, Scope,
    };

    let conn = ContextDb::fresh_in_memory();
    for (id, value) in [
        (7, "An already visible recipe."),
        (8, "Warm bread for lunch."),
    ] {
        memory(&conn, id, PROJECT, value, 1);
        let vector: Vec<_> = [1.0_f32, 0.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        conn.execute(
            "INSERT INTO memory_embeddings VALUES(?1, ?2, 'fixture-model')",
            params![id, vector],
        )
        .unwrap();
    }
    let seen = [(7, "An already visible recipe.".into())].into();
    let scope = Scope {
        harness: HOST,
        session: CHAT,
        project: Some(PROJECT),
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        seen: &seen,
        memory_enabled: true,
        git_commits_enabled: false,
        git_repository: Some(false),
        semantic: Some(Semantic {
            vector: &[1.0, 0.0],
            model_id: "fixture-model",
            chunk_model_id: "fixture-model",
        }),
    };
    let input = json!({"query":"a nourishing afternoon","sources":["memory"]});
    let prepare = || prepare(&conn, &mut Coverage::default(), &scope, &input, None).unwrap();
    let baseline = render_reply(None, &scope, prepare(), "");
    let mut observation = None;
    let output = render_observed(None, &scope, prepare(), "", Some(&mut observation));
    assert_eq!(output, baseline);
    assert!(output.lines().any(|line| line == "Warm bread for lunch."));
    assert!(!output.contains("An already visible recipe."));
    let (body, detail) = observation.unwrap().into_record(12);
    let body = serde_json::to_value(body).unwrap();
    assert_record(
        ToolView::Search,
        &body,
        json!({"outcome":"success","action":"ctx_search","effect":"none","shown":1,"total":1,"count":1,"hiddenVisible":1}),
    );
    let detail = serde_json::to_value(detail.unwrap()).unwrap();
    validate_detail(detail.as_object().unwrap()).unwrap();
    assert_eq!(detail["hits"].as_array().unwrap().len(), 1);
    assert_eq!(detail["hits"][0]["locator"]["id"], "8");
    assert_eq!(
        detail["groups"][0]["lines"],
        json!([{"how":"meaning","text":"Warm bread for lunch."}])
    );
}

#[tokio::test]
async fn memory_save_match_review_and_ordinary_merge_have_distinct_delivery_facts() {
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |_, _, _, _| {},
        history,
        |_| crate::pass::Settings::default().into(),
    );
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = project_direct(&mut harness, &_dir).await;
    let pin = pin("ctx_memory", false);
    let views = discover(&mut harness, direct, std::slice::from_ref(&pin)).await;
    for (key, action, content, expected, id) in [
        (
            "save",
            "write",
            "Keep a simple fixture.",
            "Saved memory [ID: 1] in CONSTRAINTS.",
            "1",
        ),
        (
            "match",
            "match",
            "Keep a simple fixture.",
            "Memory already exists [ID: 1] in CONSTRAINTS (seen count incremented).",
            "1",
        ),
        (
            "save-second",
            "write",
            "Keep another synthetic fact.",
            "Saved memory [ID: 2] in CONSTRAINTS.",
            "2",
        ),
    ] {
        let input =
            json!({"action":"write","level":"project","category":"CONSTRAINTS","content":content});
        let reply = result(
            &request(
                &mut harness,
                direct,
                tool_input("ctx_memory", input, key, &pin),
            )
            .await,
        );
        assert_reply(&reply, expected, false);
        let body = record(&mut events, key, &pin).await;
        assert_eq!(body["action"], action);
        assert_eq!(body["effect"], "applied");
        assert_eq!(body["ids"], id);
        assert!(body.get("label").is_none());
        let verb = if action == "match" {
            "Recognized a memory"
        } else {
            "Saved a memory"
        };
        assert_eq!(summary(manifest(&views, &pin), &body), verb);
        let detail = write(&mut events, key, &pin, "detail").await;
        assert_eq!(detail["items"][0]["id"], id);
        assert!(!detail.to_string().contains(content));
    }
    let input = json!({"action":"write","level":"global","category":"CONSTRAINTS","content":"A synthetic observation for review."});
    let review = result(
        &request(
            &mut harness,
            direct,
            tool_input("ctx_memory", input, "review", &pin),
        )
        .await,
    );
    assert!(text(&review).starts_with("Not saved as a memory: "));
    assert!(text(&review).ends_with("The fact was passed to that review."));
    let body = record(&mut events, "review", &pin).await;
    assert_record(
        ToolView::Memory,
        &body,
        json!({"outcome":"success","action":"review","effect":"applied","count":1}),
    );
    assert_eq!(
        summary(manifest(&views, &pin), &body),
        "Sent a fact for review"
    );

    let input = json!({"action":"merge","ids":[1,2],"content":"A merged synthetic constraint."});
    let reply = result(
        &request(
            &mut harness,
            direct,
            tool_input("ctx_memory", input, "merge", &pin),
        )
        .await,
    );
    assert_reply(
        &reply,
        "Merged memories [1, 2] into canonical memory [ID: 3] in CONSTRAINTS; superseded [1, 2].",
        false,
    );
    let body = record(&mut events, "merge", &pin).await;
    assert_eq!(body["ids"], json!(["3", "1", "2"]));
    assert_eq!(body["readIds"], json!(["3", "1", "2"]));
    assert_eq!(body["survivor"], "3");
    assert_eq!(body["merged"], json!(["1", "2"]));
    assert_eq!(body["count"], 2);
    let detail = write(&mut events, "merge", &pin, "detail").await;
    assert!(!detail
        .to_string()
        .contains("A merged synthetic constraint."));
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn note_pins_dispatch_identically_and_only_local_items_receive_current_text() {
    let Fixture {
        _dir,
        handler,
        mut events,
        note_id,
    } = Fixture::new();
    let db = handler.module.store_db().unwrap();
    let other = db
        .add_session_note(
            &NoteScope {
                harness: HOST.into(),
                session: "other-chat".into(),
                project: Some(PROJECT.into()),
            },
            "Not visible in this chat.",
            None,
            1,
        )
        .unwrap()
        .to_string();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = project_direct(&mut harness, &_dir).await;
    load_project_for_tools(&mut harness, direct).await;
    let reader = reader(&mut harness).await;
    let pins: Vec<_> = catalog::pin_report()
        .iter()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(' ').collect();
            (fields[0] == "ctx_note" && fields[3] == "current").then(|| {
                SchemaPin::new(fields[0], fields[2], fields[1].parse().unwrap())
                    .encode()
                    .unwrap()
            })
        })
        .collect();
    assert_eq!(pins.len(), 2);
    let views = discover(&mut harness, direct, &pins).await;
    let input = json!({"action":"read","content":"","note_ids":[]});
    let baseline = request(&mut harness, direct, named("ctx_note", input.clone())).await;
    let stored = result(&baseline);
    assert!(text(&stored).contains("A current session note."));
    assert!(!text(&stored).contains("Not visible in this chat."));

    for (index, pin) in pins.iter().enumerate() {
        let call_key = format!("note-variant-{index}");
        let reply = request(
            &mut harness,
            direct,
            tool_input("ctx_note", input.clone(), &call_key, pin),
        )
        .await;
        assert_eq!(reply.body, baseline.body);
        let body = record(&mut events, &call_key, pin).await;
        assert_record(
            ToolView::Note,
            &body,
            json!({"outcome":"success","action":"read","effect":"none","count":1,"ids":note_id,"readIds":note_id,"status":"active"}),
        );
        let detail = write(&mut events, &call_key, pin, "detail").await;
        validate_detail(detail.as_object().unwrap()).unwrap();
        assert!(!detail.to_string().contains("A current session note."));
        let read = view_read(
            &mut harness,
            reader,
            &mut events,
            "view.notes",
            &call_key,
            &[&note_id, &other],
        )
        .await;
        assert_eq!(
            read,
            json!({"items":[{"id":note_id,"found":true,"text":"A current session note.","facts":{"status":"active"}},{"id":other,"found":false}]})
        );
        samples::assert_live_note(
            manifest(&views, pin),
            &input,
            text(&stored),
            body,
            detail,
            read,
        );
    }
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_visible_project_smart_note_from_another_chat_does_not_authorize_a_page_read() {
    let Fixture {
        _dir,
        handler,
        mut events,
        note_id,
    } = Fixture::new();
    let smart = handler.module.store_db().unwrap().with_connection(|conn| {
        conn.query_row(
            "INSERT INTO notes(type,status,content,session_id,harness,project_path,created_at,updated_at)
             VALUES ('smart','ready','Another chat’s project note.','other-chat',?1,?2,1,1) RETURNING id",
            params![HOST, PROJECT], |row| row.get::<_, i64>(0),
        ).unwrap().to_string()
    });
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = project_direct(&mut harness, &_dir).await;
    load_project_for_tools(&mut harness, direct).await;
    let reader = reader(&mut harness).await;
    let pin = pin("ctx_note", false);
    let input = json!({"action":"read"});
    let baseline = request(&mut harness, direct, named("ctx_note", input.clone())).await;
    let reply = request(
        &mut harness,
        direct,
        tool_input("ctx_note", input, "smart-list", &pin),
    )
    .await;
    assert_eq!(reply.body, baseline.body);
    assert!(text(&result(&reply)).contains("Another chat’s project note."));
    let body = record(&mut events, "smart-list", &pin).await;
    assert_eq!(body["ids"], json!([smart, note_id]));
    assert_eq!(body["count"], 2);
    assert!(body.get("readIds").is_none());
    let detail = write(&mut events, "smart-list", &pin, "detail").await;
    assert!(!detail.to_string().contains("Another chat’s project note."));
    let page = view_read(
        &mut harness,
        reader,
        &mut events,
        "view.notes",
        "smart-list",
        &[&smart],
    )
    .await;
    assert_eq!(page, json!({"items":[{"id":smart,"found":false}]}));
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}
