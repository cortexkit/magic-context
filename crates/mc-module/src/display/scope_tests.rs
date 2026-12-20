use super::*;

#[tokio::test]
async fn restarted_workspace_head_falls_back_to_the_stored_reply_when_placement_is_unproven() {
    const AGENT: &str = "agent_0000000000001234";
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |db, store, key, saved| {
            let setup = saved.setup_scope.as_mut().unwrap();
            setup.project = None;
            setup.workdir = None;
            setup.agent_id = Some(AGENT.into());
            let (mut current, _) =
                crate::memory_profile::project::prepare(ContextAnswer::NotAnswering, None);
            current.profile.state = "resolved".into();
            store.keep_memory_context(key, current);
            db.with_connection(|conn| {
                memory(
                    conn,
                    7,
                    AGENT,
                    "Different current content after restart.",
                    11,
                );
                conn.execute("UPDATE memories SET level='agent' WHERE id=7", [])
                    .unwrap();
            });
        },
        |client, key| {
            history(client, key);
            let mut session: Value = serde_json::from_str(include_str!(
                "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-session.json"
            ))
            .unwrap();
            let mut reply = session[1]["reply"].take();
            reply["result"]["agent"]["agent_id"] = json!(AGENT);
            let entorhinal = client.test_entorhinal.as_ref().unwrap();
            entorhinal.answer("context.session", reply);
            // Even fresh directory data cannot supply a missing Setup placement.
            entorhinal.answer(
                "agent.fleet_identity",
                json!({
                    "result":{"agents":[{"agentId":AGENT,"role":"workspace_head",
                    "workspace":{"id":"fixture-former-workspace"},"project":null}]}
                }),
            );
        },
        |_| crate::pass::Settings::default().into(),
    );
    assert!(!handler.module.has_worker(HOST, CHAT));
    let module = handler.module.clone();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = direct(&mut harness).await;
    let reader = reader(&mut harness).await;
    let pin = pin("ctx_memory", false);
    let views = discover(&mut harness, direct, std::slice::from_ref(&pin)).await;
    let cid = harness
        .send_request(reader, named("view.memories", read_args(vec!["7".into()])))
        .await;
    for _ in 0..2 {
        catalog(&mut events, vec![provider(SERVER, SPAWN)]).await;
    }
    let failure = error(
        harness.read_reply(reader, cid).await,
        "view_scope_unavailable",
    );
    samples::assert_failed_read_falls_back(
        manifest(&views, &pin),
        serde_json::to_value(failure).unwrap(),
    );
    let key = SessionRef::new(RUNNER, HOST, CHAT);
    module
        .setup(
            Route {
                session: key.clone(),
                project: None,
                workdir: None,
                agent_id: Some(AGENT.into()),
            },
            cortexkit_role_compaction::setup::SetupRequest::new(
                catalog::Preset::Head.as_str(),
                ModelRef::new("fixture", "model"),
                100_000,
                1_000,
                provider_rules(),
                vec![],
                1,
            ),
        )
        .unwrap();
    module.idle_foreground(&key).await.unwrap();
    let read = view_read(
        &mut harness,
        reader,
        &mut events,
        "view.memories",
        "call-1",
        &["7"],
    )
    .await;
    assert_eq!(
        read,
        json!({"items":[{"id":"7","found":true,"text":"Different current content after restart.",
        "facts":{"category":"swe:constraints","level":"agent"}}]})
    );
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_discovery_transition_revokes_reads_and_queued_dispatch_without_changing_tool_replies() {
    for transition in 0..4 {
        let Fixture {
            _dir,
            handler,
            mut events,
            note_id,
        } = Fixture::new();
        let mut harness = ModuleHarness::start(|_| handler, []).await;
        let direct = project_direct(&mut harness, &_dir).await;
        load_project_for_tools(&mut harness, direct).await;
        let old_reader = reader(&mut harness).await;
        let pin = pin("ctx_note", false);
        let input = json!({"action":"dismiss","note_ids":[9999]});
        let old = request(&mut harness, direct, named("ctx_note", input.clone())).await;
        let call = |key| tool_input("ctx_note", input.clone(), key, &pin);
        let reply = request(&mut harness, direct, call("before-transition")).await;
        assert_eq!(reply.body, old.body);
        let in_flight = describe(&mut events).await;
        let reply = request(&mut harness, direct, call("queued-before-transition")).await;
        assert_eq!(reply.body, old.body);
        let args = || named("view.notes", read_args(vec![note_id.clone()]));
        let corr = harness.send_request(old_reader, args()).await;
        let mut warming = provider("fixture-second-display", 14);
        warming.ready = false;
        let live_spawn = if transition == 3 { SPAWN + 1 } else { SPAWN };
        let entries = match transition {
            0 => Some(vec![provider(SERVER, SPAWN), warming]),
            1 => Some(vec![]),
            2 => None,
            _ => Some(vec![provider(SERVER, live_spawn)]),
        };
        let Event::Catalog(check) = next_event(&mut events).await else {
            panic!("expected a fresh authority lookup")
        };
        check.send(entries).unwrap();
        error(
            harness.read_reply(old_reader, corr).await,
            "display_read_denied",
        );
        assert!(!in_flight.respond(Some(description())).await);

        let reader = harness
            .bind_route(own(
                route(39, SERVER, MODULE_LEVEL_HARNESS, "view-read", true),
                live_spawn,
            ))
            .await;
        let corr = harness.send_request(reader, args()).await;
        for _ in 0..2 {
            catalog(&mut events, vec![provider(SERVER, live_spawn)]).await;
        }
        let page = result(&harness.read_reply(reader, corr).await);
        assert_eq!(page["items"][0]["id"], note_id);
        assert_eq!(page["items"][0]["found"], true);
        assert_eq!(page["items"][0]["text"], "A current session note.");

        let fresh = request(&mut harness, direct, call("after-transition")).await;
        assert_eq!(fresh.body, old.body);
        catalog(&mut events, vec![provider(SERVER, live_spawn)]).await;
        let Event::Call(describe) = next_event(&mut events).await else {
            panic!("expected a fresh describe")
        };
        assert_eq!(describe.json["name"], "role.describe");
        assert!(describe.respond(Some(description())).await);
        catalog(&mut events, vec![provider(SERVER, live_spawn)]).await;
        let Event::Call(write) = next_event(&mut events).await else {
            panic!("expected a fresh record")
        };
        assert_eq!(write.json["arguments"]["call_key"], "after-transition");
        assert!(write.respond(Some(json!({"result":"stored"}))).await);
        assert!(events.try_recv().is_err());
        harness.shutdown().await;
    }
}
