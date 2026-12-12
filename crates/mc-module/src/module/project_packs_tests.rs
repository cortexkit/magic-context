use std::sync::atomic::AtomicUsize;

use cortexkit_role_compaction::notice::Conditions;
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::ModelRef;
use serde_json::json;

use crate::memory_profile::pack_fixtures::{compiled, compiled_at, legal, Built};

use super::memory_context_recording::{pack_identity, record, Client, Fixture, Reply, PROJECT};
use super::*;

#[tokio::test(start_paused = true)]
async fn upkeep_does_not_reuse_the_pack_of_a_folderless_setup() {
    use crate::summary::two_pass::turn_two::UpkeepAuthority;

    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let owner = &fixture.route.session;
    let authority = || {
        project_packs::turn_two_upkeep(&module.inner, owner, PROJECT)
            .unwrap()
            .authority
    };
    assert!(matches!(authority(), UpkeepAuthority::CompiledCoding));
    fixture.setup(&module).await;
    assert!(matches!(authority(), UpkeepAuthority::Live(_)));

    let folderless = Route {
        project: None,
        workdir: None,
        ..fixture.route.clone()
    };
    fixture.setup_route(&module, &folderless).await;
    assert!(matches!(authority(), UpkeepAuthority::Unavailable));
}

#[tokio::test(start_paused = true)]
async fn folderless_setup_invalidates_captured_upkeep_writes() {
    use crate::summary::two_pass::turn_two::{self, UpkeepAuthority};
    use rusqlite::params;
    use std::cell::RefCell;

    for scores_only in [false, true] {
        let fixture = Fixture::new(Reply::NoPin);
        let module = fixture.start();
        fixture.setup(&module).await;
        let owner = &fixture.route.session;
        let db = module.inner.db.as_ref().unwrap();
        let now = crate::memory_writes::now_ms();
        let request = json!({
            "model": {"provider":"test","model":"model","decision":"decision","outputTokens":1000},
            "memoryPackDigest": crate::memory_profile::bundled_swe().unwrap().digest,
            "factAttempts": if scores_only { json!({}) } else { json!({"1":0}) },
            "items": [1], "visibilityFirstFailure": now,
        });
        let reply = json!({"text": json!({"result": {
            "step":"turn_two",
            "decisions": if scores_only { json!([]) } else { json!([{"fact_id":1,"action":"new","check":"new fact"}]) },
            "scores":[{"item":1,"importance":71,"class":"durable"}],
        }}).to_string()});
        db.with_connection(|conn| -> rusqlite::Result<()> {
            conn.execute(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES ('publication', ?1, ?2, 1, 0)", params![PROJECT, owner.session],
            )?;
            conn.execute(
                "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage, session_id,
                      harness, child_session_id, carrier, state, request_json, reply_json, started_at)
                 VALUES ('saved', ?1, 'publication', 1, 'turn_two', ?2, ?3, 'child', ?4, 'replied', ?5, ?6, ?7)",
                params![PROJECT, owner.session, owner.harness, format!("ck-mc:{}", owner.runner), request.to_string(), reply.to_string(), now],
            )?;
            if !scores_only {
                conn.execute(
                    "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, state, reserved_stage_key)
                     VALUES (?1, 'publication', 0, 'CONSTRAINTS', 'A new project fact.', 'in_flight', 'saved')", [PROJECT],
                )?;
            }
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                      importance, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (42, 'project', ?1, 'swe:constraints', 'CONSTRAINTS', 'Score this memory.', 'score', 25, 1, 1, 1, 1)", [PROJECT],
            )?;
            conn.execute(
                "INSERT INTO memory_classification_items(enqueue_sequence, project_path, memory_id, saved_revision,
                      source_session_id, tool_call_part_id, save_ordinal, excerpt)
                 VALUES (1, ?1, 42, 1, ?2, 'part', 1, 'Score this memory.')", params![PROJECT, owner.session],
            )?;
            Ok(())
        }).unwrap();

        let captured = project_packs::turn_two_upkeep(&module.inner, owner, PROJECT).unwrap();
        assert!(matches!(captured.authority, UpkeepAuthority::Live(_)));
        let folderless = Route {
            project: None,
            workdir: None,
            ..fixture.route.clone()
        };
        fixture.setup_route(&module, &folderless).await;
        let captured = RefCell::new(Some(captured));
        turn_two::sweep::<Client>(
            db,
            now,
            module.inner.stop_sessions.clone(),
            |session, project| {
                assert_eq!(session, owner);
                assert_eq!(project, PROJECT);
                captured.take()
            },
        )
        .await
        .unwrap();
        assert!(captured.borrow().is_none());

        db.with_connection(|conn| {
            let writes = conn.query_row(
                "SELECT (SELECT state FROM memory_stage_attempts WHERE stage_key='saved'),
                        (SELECT count(*) FROM memories), (SELECT count(*) FROM memory_decision_receipts),
                        (SELECT state FROM memory_classification_items), (SELECT importance FROM memories WHERE id=42),
                        (SELECT count(*) FROM memory_pending_facts WHERE state='in_flight' AND reserved_stage_key='saved')",
                [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?,
                          r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?)),
            ).unwrap();
            assert_eq!(writes, ("replied".into(), 1, 0, "pending".into(), 25, i64::from(!scores_only)), "scores_only={scores_only}");
        });
    }
}

#[tokio::test(start_paused = true)]
async fn upkeep_does_not_read_an_old_projects_pack_for_the_new_project() {
    use crate::summary::two_pass::turn_two::UpkeepAuthority;

    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    let mut reassigned = fixture.route.clone();
    reassigned.project.as_mut().unwrap().id = "other-project".into();
    fixture.setup_route(&module, &reassigned).await;
    assert!(matches!(
        project_packs::turn_two_upkeep(&module.inner, &reassigned.session, "other-project")
            .unwrap()
            .authority,
        UpkeepAuthority::Unavailable,
    ));
}

/// R7: the app pack projection for each record shape, next to the v38 sample
/// set's member names.
#[tokio::test(start_paused = true)]
async fn probe_app_pack_projection_per_record_shape() {
    let samples = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/mc-app-read-samples-v38"
    );
    let sample = |name: &str| -> Value {
        let value: Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{samples}/meta-memory-pack-{name}.json")).unwrap(),
        )
        .unwrap();
        value["response"]["result"]["row"]["memory_packs"]["project"].clone()
    };
    let keys = |value: &Value| -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    let legal = legal_project(|_| {});
    let newer = compiled_at(1, "90.0.0");
    let cases: Vec<(&str, Value, Vec<Built>, Option<&str>)> = vec![
        (
            "built-in",
            record(&compiled(1), true),
            vec![],
            Some("built-in"),
        ),
        (
            "catalog-third-party",
            record(&legal.pack, true),
            vec![legal.clone()],
            Some("catalog-third-party"),
        ),
        (
            "catalog-certified",
            record(&newer.pack, true),
            vec![newer.clone()],
            Some("catalog-certified"),
        ),
        (
            "catalog-unavailable",
            record(&legal.pack, false),
            vec![],
            Some("catalog-unavailable"),
        ),
        (
            "blocked-catalog",
            blocked_record(&legal.pack),
            vec![],
            Some("blocked-catalog"),
        ),
        (
            "blocked-built-in",
            blocked_record(&compiled(1)),
            vec![],
            Some("blocked-built-in"),
        ),
        (
            "unavailable-built-in",
            record(&compiled(1), false),
            vec![],
            Some("unavailable-built-in"),
        ),
        (
            "unset",
            crate::memory_context::project_pack_tests::project_pack_reply("unset")["result"]
                ["project_pack"]
                .clone(),
            vec![],
            Some("chosen"),
        ),
    ];
    let mut mismatches = Vec::new();
    for (name, value, served, sample_name) in cases {
        let fixture = Fixture::new(Reply::NoPin);
        fixture.record(value);
        for built in served {
            fixture.serve(built);
        }
        let module = fixture.start();
        fixture.setup(&module).await;
        let meta = module
            .inner
            .app_read
            .read(
                "session_data.read",
                json!({"section":"meta","session":fixture.route.session}),
            )
            .await
            .unwrap();
        let stats = module
            .inner
            .app_read
            .read("memories.stats", json!({"level":"project","owner":PROJECT}))
            .await
            .unwrap();
        let emitted = meta["row"]["memory_packs"]["project"].clone();
        println!("probe projection {name}: meta {emitted}");
        println!(
            "probe projection {name}: stats {}",
            stats["memory_packs"]["project"]
        );
        if stats["memory_packs"]["project"] != emitted {
            mismatches.push(format!("{name}: stats differs from meta"));
        }
        if let Some(sample_name) = sample_name {
            let expected = sample(sample_name);
            if keys(&expected) != keys(&emitted)
                || expected["state"] != emitted["state"]
                || expected.get("origin") != emitted.get("origin")
                || expected.get("reason") != emitted.get("reason")
            {
                mismatches.push(format!("{name}: emitted {emitted} has another shape than sample {sample_name} {expected}"));
            }
        }
    }
    for mismatch in &mismatches {
        println!("probe projection mismatch: {mismatch}");
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

fn saved(module: &Module<Client>, key: &SessionRef) -> crate::memory_profile::MemoryContext {
    module
        .inner
        .store
        .as_ref()
        .unwrap()
        .memory_context(key)
        .unwrap()
}

fn writes(module: &Module<Client>) -> Arc<AtomicUsize> {
    let writes = Arc::new(AtomicUsize::new(0));
    module
        .inner
        .store
        .as_ref()
        .unwrap()
        .count_memory_context_writes(writes.clone());
    writes
}

fn legal_project(edit: impl FnOnce(&mut Value)) -> Built {
    legal(|manifest| {
        manifest["body"]["role"] = json!("project");
        edit(manifest);
    })
}

fn blocked_record(pack: &crate::memory_profile::fetch::PackRef) -> Value {
    let mut value = record(pack, true);
    value["status"] = json!({"blocked":true,"state":"revoked"});
    value
}

#[tokio::test(start_paused = true)]
async fn cold_app_reads_show_the_stored_catalog_choice_without_loading_it() {
    for (pack, publisher) in [
        (legal_project(|_| {}), "@acme"),
        (compiled_at(1, "90.0.0"), "@cortexkit"),
    ] {
        let fixture = Fixture::new(Reply::NoPin);
        let name = pack.id().name.clone();
        let version = pack.id().version.clone();
        fixture.record(record(&pack.pack, true));
        fixture.serve(pack);
        let module = fixture.start();
        fixture.setup(&module).await;
        drop(module);
        let restarted = fixture.start();
        let before = fixture.catalog_reads();
        let meta = restarted
            .app_read()
            .read(
                "session_data.read",
                json!({"section":"meta","session":fixture.route.session}),
            )
            .await
            .unwrap();
        let stats = restarted
            .app_read()
            .read("memories.stats", json!({"level":"project","owner":PROJECT}))
            .await
            .unwrap();
        let pack = &meta["row"]["memory_packs"]["project"];
        assert_eq!(pack, &stats["memory_packs"]["project"]);
        assert_eq!(pack["state"], "chosen");
        assert_eq!(pack["origin"], "catalog");
        assert_eq!(pack["name"], name);
        assert_eq!(pack["version"], version);
        assert_eq!(pack["publisher"]["scope"], publisher);
        assert!(pack.get("reason").is_none());
        assert_eq!(
            fixture.catalog_reads(),
            before,
            "displaying a stored choice fetches nothing"
        );
        let stored = saved(&restarted, &fixture.route.session);
        assert!(stored.loaded.is_none());
        if publisher == "@acme" {
            assert!(crate::memory_categories::refusal(&stored).is_some());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn setup_and_tool_first_use_the_stamped_root_before_the_workdir() {
    for setup in [true, false] {
        let mut fixture = Fixture::new(Reply::NoPin);
        let alternate = fixture.dir.path().join("workdir").display().to_string();
        fixture.folder_reply(&alternate, None);
        fixture.route.workdir = Some(alternate);
        fixture.record(blocked_record(&compiled(1)));
        let module = fixture.start();
        if setup {
            fixture.setup(&module).await;
        }
        assert!(
            fixture.write(&module).await.is_err(),
            "blocked record must win at Setup or tool-first entry"
        );
        assert_eq!(
            saved(&module, &fixture.route.session).profile.state,
            "blocked"
        );
        assert_eq!(fixture.reads(), (1, 1));
    }
}

#[tokio::test(start_paused = true)]
async fn live_setup_keeps_the_pack_and_row_until_the_new_load_finishes() {
    for succeeds in [true, false] {
        let fixture = Fixture::new(Reply::NoPin);
        let module = fixture.start();
        let count = writes(&module);
        fixture.setup(&module).await;
        let prior = fixture.row();
        let pack = legal_project(|_| {});
        fixture.record(record(&pack.pack, true));
        if succeeds {
            fixture.serve(pack);
        }
        let hold = fixture.hold_catalog();
        fixture.setup(&module).await;
        assert_eq!(
            fixture.row(),
            prior,
            "no interim unavailable row on a live Setup"
        );
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(
            fixture.write(&module).await.is_ok(),
            "the live pack can still save while the load is held"
        );

        hold.close();
        for _ in 0..64 {
            tokio::time::advance(Duration::from_millis(100)).await;
            module
                .idle_foreground(&fixture.route.session)
                .await
                .unwrap();
            if fixture.row() != prior {
                break;
            }
        }
        assert_eq!(
            count.load(Ordering::Relaxed),
            2,
            "one write for the final outcome only"
        );
        let outcome = saved(&module, &fixture.route.session);
        assert_eq!(
            outcome.profile.state,
            if succeeds { "resolved" } else { "unavailable" }
        );
        assert!(
            fixture.write(&module).await.is_err(),
            "the old category no longer writes after the load finishes"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn probe_tool_first_after_restart_reads_the_record_before_saving() {
    let first = Fixture::new(Reply::NoPin);
    let module = first.start();
    first.setup(&module).await;
    assert!(
        first.write(&module).await.is_ok(),
        "the unset record writes with the default pack"
    );
    let row = first.row().1;

    let after = Fixture::new(Reply::NoPin);
    after.record(blocked_record(&compiled(1)));
    let restarted = after.start();
    let key = &after.route.session;
    rusqlite::Connection::open(after.dir.path().join("sessions.db"))
        .unwrap()
        .execute(
            "INSERT INTO memory_contexts(runner, harness, session, context) VALUES(?1, ?2, ?3, ?4)",
            rusqlite::params![key.runner, key.harness, key.session, row],
        )
        .unwrap();
    assert!(
        after.write(&restarted).await.is_err(),
        "a tool-first chat must not save under its stored pack once the folder record is blocked"
    );
    assert_eq!(after.reads(), (1, 0));
    assert!(after.write(&restarted).await.is_err());
    assert_eq!(
        after.reads(),
        (1, 0),
        "the first-read rule is not a read on every call"
    );
    let count = restarted
        .context_store()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM memories", [], |row| {
                row.get::<_, i64>(0)
            })
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test(start_paused = true)]
async fn probe_one_stale_folder_does_not_stop_a_project_from_following() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    let stale_folder = "/0-deleted-agent-worktree";
    let rows: Vec<Value> = serde_json::from_str(include_str!(
        "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
    ))
    .unwrap();
    fixture.folder_reply(stale_folder, Some(rows[3]["reply"].clone()));
    let mut stale = fixture.route.clone();
    stale.session.session = "stale-worktree".into();
    stale.project.as_mut().unwrap().root = stale_folder.into();
    stale.workdir = Some(stale_folder.into());
    fixture.setup_route(&module, &stale).await;
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "resolved"
    );

    fixture.record(blocked_record(&compiled(1)));
    let before = fixture.reads().0;
    refresh(&module, &[&fixture.route.session, &stale.session]).await;
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "blocked",
        "the healthy chat must follow on the first round"
    );
    assert!(fixture.write(&module).await.is_err());
    assert_eq!(fixture.reads().0 - before, 2);
    // A folder that answered for no project no longer speaks for this one.
    for _ in 0..3 {
        refresh(&module, &[&fixture.route.session, &stale.session]).await;
    }
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "blocked"
    );
    assert_eq!(fixture.reads().0 - before, 5);
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_folder_still_follows_and_can_answer_next_round() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let mut other = fixture.route.clone();
    other.session.session = "other-worktree".into();
    let first = "/0-unanswered-worktree";
    other.project.as_mut().unwrap().root = first.into();
    other.workdir = Some(first.into());
    for route in [&fixture.route, &other] {
        fixture.setup_route(&module, route).await;
    }
    fixture.folder_reply(first, None);
    fixture.record(blocked_record(&compiled(1)));
    let before = fixture.reads().0;
    refresh(&module, &[&fixture.route.session, &other.session]).await;
    assert_eq!(fixture.reads().0 - before, 2);
    assert_eq!(saved(&module, &other.session).profile.state, "blocked");

    let healthy = fixture.route.workdir.as_deref().unwrap();
    fixture.folder_reply(healthy, None);
    refresh(&module, &[&fixture.route.session, &other.session]).await;
    assert_eq!(
        fixture.reads().0 - before,
        4,
        "no answer did not detach either chat"
    );
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "blocked"
    );
}

#[tokio::test(start_paused = true)]
async fn probe_steady_hint_stream_rounds_and_writes() {
    let fixture = Fixture::new(Reply::NoPin);
    fixture.record(record(&compiled(1), true));
    let module = fixture.start();
    fixture.setup(&module).await;
    let mut other = fixture.route.clone();
    other.session.session = "other".into();
    fixture.setup_route(&module, &other).await;
    let count = writes(&module);
    let reads_before = fixture.reads().0;
    for n in 0..600u64 {
        if n % 7 == 3 {
            fixture.registry_generation(1000 + n);
        }
        module.registry_changed();
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }
    let rounds = fixture.reads().0 - reads_before;
    assert!(
        rounds >= 10,
        "the stream is followed, not starved: {rounds}"
    );
    assert!(rounds <= 13, "at most one round per five seconds: {rounds}");
    assert_eq!(
        count.load(Ordering::Relaxed),
        0,
        "equal outcomes never write"
    );
    tokio::time::advance(Duration::from_secs(30)).await;
    tokio::task::yield_now().await;
    let settled = fixture.reads().0 - reads_before;
    assert!(settled <= rounds + 1, "no rounds without hints");
}

async fn refresh(module: &Module<Client>, keys: &[&SessionRef]) {
    module.observe_workspace_reads();
    module.registry_changed();
    module.pack_follow_reads_finished().await;
    for key in keys {
        module.idle_foreground(key).await.unwrap();
    }
}

async fn write(
    module: &Module<Client>,
    route: &Route,
    tag: &str,
    content: &str,
) -> Result<String, ModuleError> {
    module
        .tool(
            route,
            "ctx_memory",
            json!({"action":"write","category":tag,"content":content}),
        )
        .await
}

#[tokio::test(start_paused = true)]
async fn folder_record_wins_for_both_chats_even_if_agent_has_another_home_pack() {
    let fixture = Fixture::new(Reply::NoPin);
    let legal = legal_project(|_| {});
    fixture.record(record(&legal.pack, true));
    let mut other_record = record(&compiled(1), true);
    other_record["project_id"] = json!("pj-agent-home");
    fixture.agent_home_pack(other_record);
    fixture.serve(legal.clone());
    let module = fixture.start();
    let mut no_agent = fixture.route.clone();
    no_agent.agent_id = None;
    no_agent.session.session = "other".into();
    fixture.setup(&module).await;
    fixture.setup_route(&module, &no_agent).await;
    for route in [&fixture.route, &no_agent] {
        let context = saved(&module, &route.session);
        assert_eq!(
            context.profile.name.as_deref(),
            Some(legal.id().name.as_str())
        );
        assert_eq!(context.profile.state, "resolved");
        assert_eq!(context.project_id.as_deref(), Some(PROJECT));
        let fact = format!("Submit a matter log for chat {}.", route.session.session);
        assert!(write(&module, route, "MATTER_RULES", &fact).await.is_ok());
    }
    assert_eq!(fixture.reads(), (2, 1));
    assert_eq!(
        fixture.catalog_reads(),
        legal.files.len(),
        "both chats share checked files"
    );
}

#[tokio::test(start_paused = true)]
async fn provisional_folder_outcomes_retry_and_blocked_does_not_retry_from_the_tool() {
    for kind in ["lock-only", "no-dependencies", "read-failed", "blocked"] {
        let fixture = Fixture::new(Reply::NoPin);
        let pack = compiled_at(1, "90.0.0");
        let ready = record(&pack.pack, true);
        let mut pending = ready.clone();
        match kind {
            "lock-only" => pending["local"] = json!(false),
            "no-dependencies" => {
                pending.as_object_mut().unwrap().remove("dependencies");
            }
            "blocked" => pending["status"] = json!({"blocked":true,"state":"revoked"}),
            _ => {}
        }
        fixture.record(pending);
        let module = fixture.start();
        fixture.setup(&module).await;
        let first = saved(&module, &fixture.route.session);
        assert_eq!(
            first.profile.state,
            if kind == "blocked" {
                "blocked"
            } else {
                "unavailable"
            },
            "{kind}"
        );
        assert!(
            fixture.write(&module).await.is_err(),
            "fresh provisional outcomes cannot write under a built-in fallback: {kind}"
        );
        fixture.serve(pack);
        fixture.record(ready);
        tokio::time::advance(Duration::from_secs(60)).await;
        if kind == "blocked" {
            assert!(fixture.write(&module).await.is_err());
            assert_eq!(fixture.reads().0, 1);
        }
        refresh(&module, &[&fixture.route.session]).await;
        let chosen = saved(&module, &fixture.route.session);
        assert_eq!(chosen.profile.state, "resolved", "{kind}");
        assert_eq!(
            chosen.profile.version.as_deref(),
            Some("90.0.0"),
            "not the compiled copy"
        );
        assert!(fixture.write(&module).await.is_ok(), "{kind}");
    }
}

#[tokio::test(start_paused = true)]
async fn changed_live_pack_switches_writes_without_pushing_a_view_or_rewriting_an_equal_row() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let count = writes(&module);
    fixture.setup(&module).await;
    fixture.write(&module).await.unwrap();
    let sent = fixture.views();
    assert!(!sent.is_empty());
    let pack = legal_project(|_| {});
    fixture.serve(pack.clone());
    fixture.record(record(&pack.pack, true));
    let hold = fixture.hold_catalog();
    module.observe_workspace_reads();
    module.registry_changed();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    let conditions = Conditions::new(
        ModelRef::new("test", "model"),
        100_000,
        1_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
    );
    let ride = RideRequest::new(Vec::new(), 1_000, conditions);
    let begin = tokio::time::Instant::now();
    assert!(matches!(
        module.ride(&fixture.route.session, ride).await,
        Ok(RideAnswer::Nothing)
    ));
    assert!(
        begin.elapsed() < Duration::from_secs(1),
        "the request didn't wait on the catalog or time out"
    );
    assert!(
        fixture.write(&module).await.is_ok(),
        "a live chat keeps its current pack while the next one loads"
    );
    hold.close();
    module.pack_follow_reads_finished().await;
    module
        .idle_foreground(&fixture.route.session)
        .await
        .unwrap();
    assert_eq!(
        fixture.views(),
        sent,
        "the pack change must not offer a view"
    );
    assert_eq!(count.load(Ordering::Relaxed), 2);
    assert!(write(
        &module,
        &fixture.route,
        "MATTER_RULES",
        "Log releases to the client."
    )
    .await
    .is_ok());
    assert!(
        fixture.write(&module).await.is_err(),
        "the former category is not writable"
    );
    let got = module
        .tool(
            &fixture.route,
            "ctx_memory",
            json!({"action":"get","ids":[1]}),
        )
        .await
        .unwrap();
    assert!(
        got.contains("Use the test runner for checks."),
        "the old memory stays stored"
    );
    let row = fixture.row();
    fixture.registry_generation(99);
    refresh(&module, &[&fixture.route.session]).await;
    assert_eq!(fixture.row(), row);
    assert_eq!(
        count.load(Ordering::Relaxed),
        2,
        "equal marker outcomes never execute a store write"
    );
    assert_eq!(fixture.views(), sent);
}

#[tokio::test(start_paused = true)]
async fn setup_waits_only_two_seconds_and_never_stores_loading() {
    let fixture = Fixture::new(Reply::NoPin);
    let pack = legal_project(|_| {});
    fixture.record(record(&pack.pack, true));
    fixture.serve(pack);
    let hold = fixture.hold_catalog();
    let module = fixture.start();
    let start = tokio::time::Instant::now();
    let _ready = fixture.setup(&module).await;
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    let row = fixture.row().1;
    assert!(!row.contains("loading"));
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "unavailable"
    );
    let reply = module
        .inner
        .app_read
        .read(
            "session_data.read",
            json!({
                "section":"meta","session":fixture.route.session,
            }),
        )
        .await
        .unwrap();
    assert_eq!(reply["row"]["memory_packs"]["project"]["state"], "loading");
    let ctx = tokio::time::Instant::now();
    assert!(fixture.write(&module).await.is_err());
    assert_eq!(
        ctx.elapsed(),
        Duration::ZERO,
        "a tool does not wait on the catalog"
    );
    hold.add_permits(32);
    refresh(&module, &[&fixture.route.session]).await;
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "resolved"
    );
}

#[tokio::test(start_paused = true)]
async fn start_reads_changed_record_without_a_marker_and_equal_outcomes_do_not_write() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let count = writes(&module);
    fixture.setup(&module).await;
    let baseline = fixture.row();
    let pack = compiled(1);
    let mut blocked = record(&pack, true);
    blocked["status"] = json!({"blocked":true,"state":"revoked"});
    fixture.record(blocked);
    fixture.setup(&module).await;
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "blocked"
    );
    assert_ne!(fixture.row(), baseline);
    fixture.record(record(&pack, true));
    fixture.setup(&module).await;
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "resolved"
    );
    let row = fixture.row();
    fixture.registry_generation(99);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads().0, 4, "exactly one folder read per Setup");
    assert_eq!(fixture.row(), row);
    assert_eq!(count.load(Ordering::Relaxed), 3);
    assert_eq!(
        fixture.catalog_reads(),
        0,
        "an exact compiled pack needs no member reads"
    );
}

#[tokio::test(start_paused = true)]
async fn nightly_reads_the_folder_record_with_no_live_chats_or_marker() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let mut stale = crate::memory_categories::pack_state_tests::context("unavailable", PROJECT);
    stale.project_id = Some(PROJECT.into());
    module
        .inner
        .store
        .as_ref()
        .unwrap()
        .keep_memory_context(&fixture.route.session, stale.clone());
    module.inner.session_projects.lock().unwrap().insert(
        fixture.route.session.clone(),
        fixture.route.project.clone().unwrap(),
    );
    assert!(module.inner.workers.lock().unwrap().is_empty());

    let pack = compiled(1);
    let mut blocked = record(&pack, true);
    blocked["status"] = json!({"blocked":true,"state":"revoked"});
    fixture.record(blocked);
    let settings = crate::dreamer::engine::Settings::default();
    let engine = crate::dreamer::engine::Engine::new("this", crate::dreamer::tasks());
    let db = module.context_store().unwrap();
    let scheduled = || {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT count(*) FROM dream_schedules WHERE level = 'project' AND owner_id = ?1",
                [PROJECT],
                |row| row.get::<_, i64>(0),
            )
        })
        .unwrap()
    };
    module
        .learn_dreamer_projects(db, &engine, &settings, now_ms())
        .await;
    assert_eq!(scheduled(), 0);
    // The last Setup aged out. The project already participates in nightly
    // maintenance and must still follow its folder record.
    module.inner.session_projects.lock().unwrap().clear();
    fixture.record(record(&pack, true));
    module
        .learn_dreamer_projects(db, &engine, &settings, now_ms())
        .await;
    assert!(scheduled() > 0);
    assert_eq!(
        fixture.reads(),
        (2, 0),
        "two nightly rounds and no agent reads"
    );
    assert_eq!(
        saved(&module, &fixture.route.session),
        stale,
        "nightly never writes a chat's row"
    );
}

#[tokio::test]
async fn nightly_checks_only_due_folders_and_forgets_three_consecutive_mismatches() {
    let fixture = Fixture::new(Reply::NoPin);
    fixture.record(record(&compiled(1), true));
    let module = fixture.start();
    module.inner.session_projects.lock().unwrap().insert(
        fixture.route.session.clone(),
        fixture.route.project.clone().unwrap(),
    );
    let db = module.context_store().unwrap();
    let engine = crate::dreamer::engine::Engine::new("this", crate::dreamer::tasks());
    let settings = crate::dreamer::engine::Settings::default();
    let now = now_ms();
    assert!(module
        .learn_dreamer_projects(db, &engine, &settings, now)
        .await
        .contains(PROJECT));
    assert_eq!(
        fixture.reads().0,
        1,
        "discovery must learn even without a due row"
    );
    assert!(module
        .learn_dreamer_projects(db, &engine, &settings, now)
        .await
        .is_empty());
    assert_eq!(
        fixture.reads().0,
        1,
        "future schedules don't reread the pack"
    );
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE dream_schedules SET next_due_at=?1 WHERE level='project' AND owner_id=?2",
            rusqlite::params![now, PROJECT],
        )
    })
    .unwrap();

    let rows: Vec<Value> = serde_json::from_str(include_str!(
        "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
    ))
    .unwrap();
    let wrong = rows[3]["reply"].clone();
    let (_, root) = module.pack_folders_for_sessions().pop().unwrap();
    fixture.folder_reply(&root, Some(wrong.clone()));
    assert!(module
        .learn_dreamer_projects(db, &engine, &settings, now)
        .await
        .is_empty());
    fixture.folder_reply(&root, None);
    assert!(module
        .learn_dreamer_projects(db, &engine, &settings, now)
        .await
        .is_empty());
    fixture.folder_reply(&root, Some(wrong));
    for read in 4..=6 {
        assert!(module
            .learn_dreamer_projects(db, &engine, &settings, now)
            .await
            .is_empty());
        assert_eq!(fixture.reads().0, read);
    }
    assert!(module
        .learn_dreamer_projects(db, &engine, &settings, now)
        .await
        .is_empty());
    assert_eq!(
        fixture.reads().0,
        6,
        "old Setup entries do not rediscover a rejected folder"
    );
    assert!(!module
        .inner
        .dreamer_folders
        .lock()
        .unwrap()
        .learned
        .contains_key(PROJECT));
}

#[tokio::test(start_paused = true)]
async fn a_hundred_marker_moves_in_one_second_coalesce_into_one_round_per_project() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    let mut other = fixture.route.clone();
    other.session.session = "other-worktree".into();
    other.workdir = Some(fixture.dir.path().join("worktree").display().to_string());
    other.project.as_mut().unwrap().root = other.workdir.clone().unwrap();
    fixture.setup_route(&module, &other).await;
    module.observe_workspace_reads();
    for _ in 0..100 {
        module.registry_changed();
        tokio::time::advance(Duration::from_millis(10)).await;
    }
    assert_eq!(
        fixture.reads().0,
        2,
        "the five-second floor holds the burst"
    );
    module.pack_follow_reads_finished().await;
    assert_eq!(
        fixture.reads().0,
        3,
        "one round and one read despite two folders"
    );
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(fixture.reads().0, 3, "no empty rounds");
}

#[tokio::test(start_paused = true)]
async fn catalog_parent_comes_from_the_project_record_dependencies() {
    let fixture = Fixture::new(Reply::NoPin);
    let parent = compiled_at(0, "90.0.0");
    let pack = legal_project(|env| {
        env["requires"]["packages"]["@cortexkit/memory-base"] = json!("=90.0.0")
    });
    let mut reply = record(&pack.pack, true);
    let mut dependency = pack_identity(&parent.pack);
    dependency["role"] = json!("base");
    dependency["local"] = json!(true);
    reply["dependencies"] = json!([dependency]);
    fixture.record(reply);
    fixture.serve(parent);
    fixture.serve(pack);
    let module = fixture.start();
    fixture.setup(&module).await;
    assert_eq!(
        saved(&module, &fixture.route.session).profile.state,
        "resolved"
    );
}

#[tokio::test(start_paused = true)]
async fn resolved_catalog_rows_keep_only_the_decision_needed_by_a_rollback_reader() {
    let fixture = Fixture::new(Reply::NoPin);
    let pack = legal_project(|_| {});
    fixture.record(record(&pack.pack, true));
    fixture.serve(pack);
    let module = fixture.start();
    fixture.setup(&module).await;
    let row = fixture.row().1;
    let cold = saved(&module, &fixture.route.session);
    assert_eq!(cold.profile.state, "resolved");
    assert!(cold.loaded.is_none());
    assert!(crate::memory_categories::Categories::of_context(&cold)
        .refused()
        .is_some());
    assert!(!row.contains("loading"));
    if let Some(path) = std::env::var_os("MC_PROJECT_PACK_ROLLBACK_ROW") {
        let path = std::path::PathBuf::from(path);
        std::fs::write(&path, row).unwrap();
        let pack = compiled_at(1, "90.0.0");
        fixture.record(record(&pack.pack, true));
        fixture.serve(pack);
        fixture.setup(&module).await;
        refresh(&module, &[&fixture.route.session]).await;
        let context = saved(&module, &fixture.route.session);
        assert_eq!(context.profile.version.as_deref(), Some("90.0.0"));
        std::fs::write(path.with_file_name("newer-built-in.json"), fixture.row().1).unwrap();
    }
}
