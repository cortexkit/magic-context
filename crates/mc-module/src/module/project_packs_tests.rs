use std::sync::atomic::AtomicUsize;

use cortexkit_bus_trait::Register;
use cortexkit_role_compaction::notice::Conditions;
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::ModelRef;
use serde_json::json;

use crate::memory_profile::pack_fixtures::{compiled, compiled_at, legal, Built};

use super::memory_context_recording::{pack_identity, record, Client, Fixture, Reply, PROJECT};
use super::*;

#[tokio::test(start_paused = true)]
async fn a_summary_only_stamp_creates_no_project_at_setup_and_cannot_choose_its_pack() {
    use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY as KEY;
    let mut fixture = Fixture::new(Reply::NoPin);
    let mut registered = placed(Some(KEY), None);
    let mut choice = blocked_record(&compiled(1));
    choice["project_id"] = json!(KEY);
    registered["result"]["project_pack"] = choice;
    fixture.project_reply(registered);
    fixture.route.project.as_mut().unwrap().id = KEY.into();
    let module = fixture.start();
    fixture.setup(&module).await;
    assert!(!module
        .inner
        .session_projects
        .lock()
        .unwrap()
        .contains_key(&fixture.route.session));
    // The stamped folder is not a usable project record, even if the service
    // answers with that same ID and an explicit pack choice.
    assert_ne!(
        saved(&module, &fixture.route.session).profile.state,
        "blocked"
    );
    let before = fixture.reads();
    refresh(&module, &[&fixture.route.session]).await;
    assert_eq!(
        fixture.reads(),
        before,
        "a reserved stamp is not polled as a live project"
    );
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

/// After a restart the module can bring a chat back by itself, with the packs
/// it saved. Those stay a saved word: the chat's first tool call reads the
/// record all the same.
#[tokio::test(start_paused = true)]
async fn a_quiet_chat_brought_back_still_reads_the_record_before_saving() {
    let fixture = Fixture::new(Reply::NoPin);
    let key = &fixture.route.session;
    let module = fixture.start();
    fixture.setup(&module).await;
    assert!(fixture.write(&module).await.is_ok());
    module.idle(key).await.unwrap();
    drop(module);

    fixture.record(blocked_record(&compiled(1)));
    let restarted = fixture.start();
    let before = fixture.reads().0;
    restarted
        .resume_wrapups(vec![super::lifecycle::WaitingWrapup {
            session: key.clone(),
            tries: 0,
            at_ms: 0,
        }])
        .await;
    assert_eq!(fixture.reads().0, before);
    assert!(
        restarted.inner.workers.lock().unwrap().contains_key(key),
        "the chat is back"
    );
    assert!(fixture.write(&restarted).await.is_err());
    assert_eq!(fixture.reads().0, before + 1);
}

/// The store keeps a pack's name, not its text. A chat that a start brings
/// back gets the text before anything is decided with it, or is left for later.
#[tokio::test(start_paused = true)]
async fn a_quiet_chat_brought_back_gets_the_text_of_its_pack_first() {
    let pack = legal_project(|_| {});
    let fixture = Fixture::new(Reply::NoPin);
    fixture.record(record(&pack.pack, true));
    fixture.serve(pack.clone());
    let key = &fixture.route.session;
    let module = fixture.start();
    fixture.setup(&module).await;
    module.idle(key).await.unwrap();
    drop(module);

    for served in [false, true] {
        if served {
            fixture.serve(pack.clone());
        } else {
            fixture.stop_serving();
        }
        let restarted = fixture.start();
        let inner = &restarted.inner;
        let store = inner.store.clone();
        let saved = store.as_ref().unwrap().peek_state(key).unwrap().unwrap();
        let mut chat = Session::restore_cold(key, saved, None, inner.db.clone(), store);
        super::project_packs::load_saved(inner, fixture.route.agent_id.as_deref(), &mut chat);
        chat.memory_context_not_read_yet();
        let lacks_pack = |chat: &Session| chat.current_memory_context().unwrap().lacks_pack();
        assert!(lacks_pack(&chat));
        let (worker, _jobs) = tokio::sync::mpsc::unbounded_channel();
        let brought = super::project_packs::bring_text(inner, &mut chat, &worker.downgrade()).await;
        assert_eq!(brought, served);
        assert_eq!(lacks_pack(&chat), !served);
    }
}

#[tokio::test(start_paused = true)]
async fn probe_one_stale_folder_does_not_stop_a_project_from_following() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    set_up(&fixture, &module, &[&fixture.route]).await;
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
    set_up(&fixture, &module, &[&stale]).await;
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
    set_up(&fixture, &module, &[&fixture.route, &other]).await;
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

const TEAM: &str = "ws-team";

/// Entorhinal's answer that a folder belongs to `project` in `workspace`.
fn placed(project: Option<&str>, workspace: Option<&str>) -> Value {
    let rows: Vec<Value> = serde_json::from_str(include_str!(
        "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
    ))
    .unwrap();
    let mut reply = rows[2]["reply"].clone();
    reply["result"]["project_id"] = json!(project);
    reply["result"]["workspace_id"] = json!(workspace);
    reply
}

async fn write_for_workspace(
    module: &Module<Client>,
    route: &Route,
    content: &str,
) -> Result<String, ModuleError> {
    module
        .tool(
            route,
            "ctx_memory",
            json!({"action":"write","level":"workspace","category":"CONSTRAINTS","content":content}),
        )
        .await
}

fn workspace_memories(module: &Module<Client>) -> Vec<(String, String)> {
    module.context_store().unwrap().with_connection(|conn| {
        conn.prepare("SELECT owner_id, content FROM memories WHERE level = 'workspace' ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    })
}

/// Entorhinal says that the chat's folder is another project's now, or no
/// project's. The chat leaves the former workspace at once, however the
/// answer reaches it, and keeps its project and pack. No answer at all
/// changes nothing.
#[tokio::test(start_paused = true)]
async fn a_folder_that_left_its_project_takes_the_chat_out_of_the_workspace() {
    for way in ["live", "setup", "tool"] {
        for now in [Some("pj-other"), None] {
            let fixture = Fixture::new(Reply::NoPin);
            let folder = fixture.route.workdir.clone().unwrap();
            fixture.folder_reply(&folder, Some(placed(Some(PROJECT), Some(TEAM))));
            let mut module = fixture.start();
            fixture.setup(&module).await;
            let key = &fixture.route.session;
            write_for_workspace(&module, &fixture.route, "Releases need two approvals.")
                .await
                .unwrap();
            let before = saved(&module, key);
            assert_eq!(before.workspace_id.as_deref(), Some(TEAM));

            fixture.folder_reply(&folder, None);
            refresh(&module, &[key]).await;
            fixture.setup(&module).await;
            assert_eq!(saved(&module, key), before, "{way}: no answer");

            fixture.folder_reply(&folder, Some(placed(now, Some("ws-other"))));
            match way {
                "live" => refresh(&module, &[key]).await,
                "setup" => {
                    fixture.setup(&module).await;
                }
                // The first call of a new process asks again.
                _ => {
                    drop(module);
                    module = fixture.start();
                }
            }
            assert_eq!(
                write_for_workspace(&module, &fixture.route, "Filed too late.").await,
                Err(ModuleError::Tool(
                    "Error: This session's project is in no workspace; memory was not saved."
                        .into()
                )),
                "{way} {now:?}"
            );
            assert_eq!(
                workspace_memories(&module),
                [(TEAM.into(), "Releases need two approvals.".into())]
            );
            let after = saved(&module, key);
            assert_eq!(after.workspace_id, None, "{way} {now:?}");
            assert_eq!(after.project_id.as_deref(), Some(PROJECT));
            assert_eq!(after.profile, before.profile);
            assert!(fixture.write(&module).await.is_ok(), "{way} {now:?}");
        }
    }
}

/// A chat that is set up in another project while Entorhinal gives no answer
/// keeps neither the pack nor the workspace it had in the former one.
#[tokio::test(start_paused = true)]
async fn a_chat_set_up_in_another_project_without_an_answer_leaves_the_former_context() {
    for restarted in [false, true] {
        let fixture = Fixture::new(Reply::NoPin);
        let folder = fixture.route.workdir.clone().unwrap();
        fixture.folder_reply(&folder, Some(placed(Some(PROJECT), Some(TEAM))));
        let mut module = fixture.start();
        fixture.setup(&module).await;
        let key = &fixture.route.session;
        assert_eq!(saved(&module, key).project_id.as_deref(), Some(PROJECT));

        if restarted {
            drop(module);
            module = fixture.start();
        }
        fixture.folder_reply(&folder, None);
        let mut other = fixture.route.clone();
        other.project.as_mut().unwrap().id = "pj-other".into();
        fixture.setup_route(&module, &other).await;
        let silent = saved(&module, key);
        assert_eq!(
            (silent.project_id, silent.workspace_id),
            (None, None),
            "restarted: {restarted}"
        );
        assert!(
            write_for_workspace(&module, &other, "Filed in the wrong workspace.")
                .await
                .is_err()
        );
        assert!(workspace_memories(&module).is_empty());

        fixture.folder_reply(&folder, Some(placed(Some("pj-other"), Some("ws-other"))));
        refresh(&module, &[key]).await;
        write_for_workspace(&module, &other, "Filed in its own workspace.")
            .await
            .unwrap();
        assert_eq!(
            workspace_memories(&module),
            [("ws-other".into(), "Filed in its own workspace.".into())]
        );
    }
}

/// A new chat whose first Setup got no answer from Entorhinal saves facts
/// about its project, and none about the person until the first answer.
#[tokio::test(start_paused = true)]
async fn a_fact_about_the_person_waits_for_entorhinals_first_answer() {
    let fixture = Fixture::new(Reply::ProjectMissing);
    let module = fixture.start();
    fixture.setup(&module).await;
    let observe = || {
        module.tool(
            &fixture.route,
            "ctx_memory",
            json!({"action":"write","level":"global","category":"PREFERENCES","content":"Prefers short answers."}),
        )
    };
    let observed = || {
        module.context_store().unwrap().with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM memory_observations", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        })
    };
    assert!(fixture.write(&module).await.is_ok());
    let Err(ModuleError::Tool(refused)) = observe().await else {
        panic!("the fact must be refused");
    };
    assert!(refused.contains("memory was not saved"), "{refused}");
    assert_eq!(observed(), 0);

    fixture.reply(Reply::NoPin);
    tokio::time::advance(Duration::from_secs(60)).await;
    observe().await.unwrap();
    assert_eq!(observed(), 1);
}

/// Setups for a test with several chats: the paused clock must not jump over
/// the quiet time of the first one while the next one still reads.
async fn set_up(fixture: &Fixture, module: &Module<Client>, routes: &[&Route]) {
    crate::embedding::circuit_tests::with_running_clock("the Setups", async {
        for route in routes {
            fixture.setup_route(module, route).await;
        }
    })
    .await;
}

async fn refresh(module: &Module<Client>, keys: &[&SessionRef]) {
    // The reads run on real threads. While the runtime only waits for them,
    // the paused clock would jump on and end the chats as quiet ones.
    crate::embedding::circuit_tests::with_running_clock("the pack refresh", async {
        module.observe_workspace_reads();
        module.registry_changed();
        module.pack_follow_reads_finished().await;
        for key in keys {
            module.idle_foreground(key).await.unwrap();
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_install_marker_applies_newly_available_pack_to_an_existing_chat() {
    let fixture = Fixture::new(Reply::NoPin);
    let pack = legal_project(|_| {});
    fixture.record(record(&pack.pack, false));
    fixture.serve(pack.clone());
    let module = fixture.start();
    fixture.setup(&module).await;
    let key = &fixture.route.session;
    assert_eq!(saved(&module, key).profile.state, "unavailable");

    let bus = crate::bus::tests::TestBus::new();
    let activation = module.spawn_memory_pack_activation(bus.bus(), None);
    let processed = || {
        tokio::time::timeout(
            Duration::from_secs(10),
            activation.install_marker_processed(),
        )
    };
    processed().await.unwrap(); // Initial snapshot: no marker yet.

    let before = fixture.reads().0;
    fixture.record(record(&pack.pack, true));
    module.observe_workspace_reads();
    // The activated pack has dependencies now, with no change to the registry stamp.
    bus.kv
        .put(
            "catalog.install",
            br#"{"generation":2,"incarnation":"fixture"}"#.to_vec(),
        )
        .await
        .unwrap();
    processed().await.unwrap();
    module.pack_follow_reads_finished().await;
    module.idle_foreground(key).await.unwrap();

    assert_eq!(fixture.reads().0, before + 1);
    let current = saved(&module, key);
    assert_eq!(current.profile.state, "resolved");
    assert_eq!(
        current.profile.name.as_deref(),
        Some(pack.id().name.as_str())
    );
}

#[tokio::test(start_paused = true)]
async fn setup_and_pack_notice_release_a_quiet_chats_stale_stages_immediately() {
    use crate::memory_profile::visibility;
    use crate::summary::two_pass::turn_two::RELEASED_ON_PACK_CHANGE;
    use rusqlite::params;

    for notice in [false, true] {
        let fixture = Fixture::new(Reply::NoPin);
        let previous = legal_project(|_| {});
        fixture.record(record(&previous.pack, true));
        fixture.serve(previous);
        let module = fixture.start();
        fixture.setup(&module).await;
        let old = saved(&module, &fixture.route.session)
            .profile
            .digest
            .unwrap();
        let coding = crate::memory_profile::bundled_swe().unwrap();
        assert_ne!(old, coding.digest);

        let quiet = SessionRef::new("runner", "mock", "quiet");
        assert!(!module.inner.workers.lock().unwrap().contains_key(&quiet));
        let db = module.context_store().unwrap();
        let generation = visibility::generation();
        let current_process = visibility::process_token();
        let cases = [
            (
                "old-pack",
                PROJECT,
                old.as_str(),
                Some(old.as_str()),
                generation,
                current_process,
                true,
            ),
            (
                "old-reader",
                PROJECT,
                coding.digest.as_str(),
                None,
                generation,
                current_process,
                true,
            ),
            (
                "old-generation",
                PROJECT,
                coding.digest.as_str(),
                Some(coding.digest.as_str()),
                i64::MAX as u64,
                current_process,
                true,
            ),
            (
                "matching",
                PROJECT,
                coding.digest.as_str(),
                Some(coding.digest.as_str()),
                generation,
                current_process,
                false,
            ),
            (
                "other-project",
                "another-project",
                old.as_str(),
                Some(old.as_str()),
                generation,
                current_process,
                false,
            ),
            (
                "old-process",
                PROJECT,
                old.as_str(),
                Some(old.as_str()),
                generation,
                "earlier process",
                false,
            ),
        ];
        db.with_connection(|conn| {
            for (stage, project, pack, reader, generation, process, _) in cases {
                let stamp = json!({"memoryPackDigest":pack, "memoryReaderDigest":reader,
                    "visibilityGeneration":generation, "visibilityProcess":process});
                conn.execute(
                    "INSERT INTO memory_publications(publication_id, project_path, source_session_id)
                     VALUES (?1, ?2, ?3)", params![stage, project, quiet.session],
                ).unwrap();
                conn.execute(
                    "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
                        stage, session_id, harness, carrier, state, request_json, started_at)
                     VALUES (?1, ?2, ?1, 1, 'turn_two', ?3, 'mock', 'ck-mc:runner', 'sending', ?4, 1)",
                    params![stage, project, quiet.session, stamp.to_string()],
                ).unwrap();
                conn.execute(
                    "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, state, reserved_stage_key)
                     VALUES (?2, ?1, 0, 'CONSTRAINTS', 'A held fact.', 'in_flight', ?1)",
                    params![stage, project],
                ).unwrap();
            }
        });

        fixture.record(record(&compiled(1), true));
        if notice {
            refresh(&module, &[&fixture.route.session]).await;
        } else {
            fixture.setup(&module).await;
        }
        assert_eq!(
            saved(&module, &fixture.route.session)
                .profile
                .digest
                .as_deref(),
            Some(coding.digest.as_str())
        );
        assert!(!module.inner.workers.lock().unwrap().contains_key(&quiet));
        db.with_connection(|conn| {
            for (stage, _, _, _, _, _, stale) in cases {
                let got: (String, String, i64, Option<String>) = conn
                    .query_row(
                        "SELECT s.state, f.state, f.fact_attempts, f.reserved_stage_key
                     FROM memory_stage_attempts s JOIN memory_pending_facts f USING (publication_id)
                     WHERE s.stage_key = ?1",
                        [stage],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .unwrap();
                let expected = if stale {
                    (RELEASED_ON_PACK_CHANGE.into(), "retryable".into(), 1, None)
                } else {
                    ("sending".into(), "in_flight".into(), 0, Some(stage.into()))
                };
                assert_eq!(got, expected, "stage: {stage}, notice: {notice}");
            }
        });
    }
}

/// A chat applies the reply an earlier module process saved for it as soon as
/// it is set up again and its pack is known, without a new summary.
#[tokio::test(start_paused = true)]
async fn setup_after_a_restart_applies_the_chats_saved_second_turn() {
    let fixture = Fixture::new(Reply::NoPin);
    let first = fixture.start();
    fixture.setup(&first).await;
    drop(first);
    let coding = crate::memory_profile::bundled_swe().unwrap();
    let key = &fixture.route.session;
    let request = json!({
        "model": {"provider": "test", "model": "model", "decision": "decision",
                  "outputTokens": 1000, "childHarness": "mock"},
        "factAttempts": {"1": 0},
        "items": [],
        "memoryPack": coding.name,
        "memoryPackDigest": coding.digest,
        "memoryReaderDigest": coding.digest,
        "visibilityGeneration": 0,
        "visibilityProcess": "earlier process",
    });
    let text = json!({"result": {"step": "turn_two", "decisions": [
        {"fact_id": 1, "action": "new", "check": "new fact"}
    ]}})
    .to_string();
    ContextDb::open(&fixture.dir.path().join("context.db"))
        .unwrap()
        .with_connection(|conn| -> rusqlite::Result<()> {
            conn.execute(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id)
                 VALUES ('publication', ?1, ?2)",
                [PROJECT, &key.session],
            )?;
            conn.execute(
                "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage,
                     session_id, harness, child_session_id, carrier, state, request_json, reply_json, started_at)
                 VALUES ('saved', ?1, 'publication', 1, 'turn_two', ?2, ?3, 'child', ?4, 'replied', ?5, ?6, ?7)",
                rusqlite::params![
                    PROJECT,
                    key.session,
                    key.harness,
                    format!("ck-mc:{}", key.runner),
                    request.to_string(),
                    json!({"text": text, "lengthCapped": false}).to_string(),
                    now_ms()
                ],
            )?;
            conn.execute(
                "INSERT INTO memory_pending_facts(id, project_path, publication_id, fact_index, category, content, state, reserved_stage_key)
                 VALUES (1, ?1, 'publication', 0, 'CONSTRAINTS', 'Releases need two reviewers.', 'in_flight', 'saved')",
                [PROJECT],
            )?;
            Ok(())
        })
        .unwrap();

    let module = fixture.start();
    fixture.setup(&module).await;
    module.idle_foreground(key).await.unwrap();
    let applied: (String, String, i64) = module
        .context_store()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row(
                "SELECT s.state, f.state, (SELECT COUNT(*) FROM memories WHERE content = f.content)
                 FROM memory_stage_attempts s JOIN memory_pending_facts f USING (publication_id)
                 WHERE s.stage_key = 'saved'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .unwrap();
    assert_eq!(applied, ("resolved".into(), "applied".into(), 1));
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
    // Hold the clock: the load gives up after a while.
    let reply = crate::embedding::circuit_tests::without_auto_advance(
        "the app read",
        module.inner.app_read.read(
            "session_data.read",
            json!({
                "section":"meta","session":fixture.route.session,
            }),
        ),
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

/// Which projects get nightly maintenance is the user's choice alone: a
/// project's own settings file that switches maintenance on for its project
/// schedules nothing while the user's settings leave the project off.
#[tokio::test]
async fn a_project_file_cannot_switch_on_maintenance_the_user_leaves_off() {
    let fixture = Fixture::new(Reply::NoPin);
    fixture.record(record(&compiled(1), true));
    let module = fixture.start();
    module.inner.session_projects.lock().unwrap().insert(
        fixture.route.session.clone(),
        fixture.route.project.clone().unwrap(),
    );
    let db = module.context_store().unwrap();
    let engine = crate::dreamer::engine::Engine::new("this", crate::dreamer::tasks());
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
    let folder = fixture.dir.path();
    std::fs::create_dir_all(folder.join(".cortexkit")).unwrap();
    std::fs::write(
        folder.join(".cortexkit/magic-context.jsonc"),
        json!({"dreamer": {
            "maintenance_default": "all",
            "project_settings": {PROJECT: {"maintenance": "on"}}
        }})
        .to_string(),
    )
    .unwrap();
    let user = folder.join("user.jsonc");
    let settings_for = |settings: Value| {
        std::fs::write(&user, settings.to_string()).unwrap();
        crate::config::Config::Files(crate::config::Loader::with_user_path(user.clone()))
            .dreamer()
            .unwrap()
    };
    let left_off = settings_for(json!({"dreamer": {"maintenance_default": "listed"}}));
    module
        .learn_dreamer_projects(db, &engine, &left_off, now_ms())
        .await;
    assert_eq!(scheduled(), 0);
    // The user's own settings switch it on, and its tasks are scheduled.
    let switched_on = settings_for(json!({"dreamer": {
        "maintenance_default": "listed",
        "project_settings": {PROJECT: {"maintenance": "on"}}
    }}));
    module
        .learn_dreamer_projects(db, &engine, &switched_on, now_ms())
        .await;
    assert!(scheduled() > 0);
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

/// The first view a harness switch makes is rendered from the old chat's
/// stored memory context, which names a catalog pack but doesn't hold it. A
/// pack that a chat already uses is taken from memory; after a restart it is
/// loaded again. When that fails, the stored context is all there is.
#[tokio::test(start_paused = true)]
async fn a_stored_chats_memories_come_with_the_pack_that_shows_them() {
    use crate::memory_profile::visibility::Reader;
    let fixture = Fixture::new(Reply::NoPin);
    let pack = legal_project(|_| {});
    fixture.record(record(&pack.pack, true));
    fixture.serve(pack);
    let module = fixture.start();
    fixture.setup(&module).await;
    let chat = &fixture.route.session;
    let stored = saved(&module, chat);
    assert!(Reader::checked_for_session(Some(&stored)).is_none());

    let reads = fixture.catalog_reads();
    let context_reads = fixture.reads();
    let warm = module.memories_of(chat).await.unwrap().unwrap();
    assert!(Reader::checked_for_session(Some(&warm)).is_some());
    assert!(warm.same_outcome(&stored));
    assert_eq!(fixture.catalog_reads(), reads);
    assert_eq!(
        fixture.reads(),
        context_reads,
        "an already loaded pack needs no context lookup"
    );

    let restarted = fixture.start();
    let cold = restarted.memories_of(chat).await.unwrap().unwrap();
    assert!(Reader::checked_for_session(Some(&cold)).is_some());
    assert!(cold.same_outcome(&stored));
    assert!(fixture.catalog_reads() > reads);

    fixture.stop_serving();
    let restarted = fixture.start();
    let without = restarted.memories_of(chat).await.unwrap().unwrap();
    assert!(Reader::checked_for_session(Some(&without)).is_none());
    assert!(without.same_outcome(&stored));

    let unknown = SessionRef::new("runner", "mock", "never-set-up");
    assert!(module.memories_of(&unknown).await.unwrap().is_none());

    // An unreadable state is not a chat without one: the switch waits rather
    // than make a first view that lacks the pack's memories.
    let sessions = rusqlite::Connection::open(module.store_paths().unwrap().1).unwrap();
    sessions
        .execute_batch("ALTER TABLE sessions RENAME TO sessions_hidden")
        .unwrap();
    assert!(module.memories_of(chat).await.is_err());
}

/// A chat whose route names no project still reads the project's folder.
/// It gets the folder's project ID but not the project's pack record, so its
/// outcome does not describe the pack the project's stamped chats use. Its
/// Setup must not release a stamped chat's send that matches the project's
/// pack, reader and generation.
#[tokio::test(start_paused = true)]
async fn an_unstamped_chat_does_not_release_a_send_that_matches_the_projects_pack() {
    use crate::memory_profile::visibility;
    use rusqlite::params;

    let fixture = Fixture::new(Reply::NoPin);
    let pack = legal_project(|_| {});
    fixture.record(record(&pack.pack, true));
    fixture.serve(pack);
    let module = fixture.start();
    fixture.setup(&module).await;
    let digest = saved(&module, &fixture.route.session)
        .profile
        .digest
        .unwrap();
    let db = module.context_store().unwrap();
    let quiet = SessionRef::new("runner", "mock", "quiet");
    let stage = "current-pack";
    let generation = visibility::generation();
    db.with_connection(|conn| {
        // On a slow computer, a background writer of the module can hold the
        // lock for longer than this connection usually waits.
        conn.busy_timeout(Duration::from_secs(10))?;
        let stamp = json!({"memoryPackDigest":digest, "memoryReaderDigest":digest,
            "visibilityGeneration":generation, "visibilityProcess":visibility::process_token()});
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id)
             VALUES (?1, ?2, ?3)",
            params![stage, PROJECT, quiet.session],
        )?;
        conn.execute(
            "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
                stage, session_id, harness, carrier, state, request_json, started_at)
             VALUES (?1, ?2, ?1, 1, 'turn_two', ?3, 'mock', 'ck-mc:runner', 'sending', ?4, 1)",
            params![stage, PROJECT, quiet.session, stamp.to_string()],
        )?;
        conn.execute(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, state, reserved_stage_key)
             VALUES (?2, ?1, 0, 'CONSTRAINTS', 'A held fact.', 'in_flight', ?1)",
            params![stage, PROJECT],
        )?;
        conn.busy_timeout(crate::context_db::CONTEXT_BUSY_TIMEOUT)
    })
    .unwrap();
    let held = || {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT s.state, f.state, f.fact_attempts
                 FROM memory_stage_attempts s JOIN memory_pending_facts f USING (publication_id)
                 WHERE s.stage_key = ?1",
                [stage],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
        })
        .unwrap()
    };
    let sending = ("sending".to_owned(), "in_flight".to_owned(), 0);

    // Control: the stamped chat's own Setup sees the same pack and keeps the send.
    fixture.setup(&module).await;
    assert_eq!(
        held(),
        sending,
        "the stamped chat's Setup releases its matching send"
    );

    let mut plain = fixture.route.clone();
    plain.session = SessionRef::new("runner", "mock", "plain");
    plain.project = None;
    plain.agent_id = None;
    fixture.setup_route(&module, &plain).await;
    let unstamped = saved(&module, &plain.session);
    assert_eq!(unstamped.project_id.as_deref(), Some(PROJECT));
    assert_ne!(unstamped.profile.digest.as_deref(), Some(digest.as_str()));
    assert_eq!(
        visibility::generation(),
        generation,
        "no pack was checked meanwhile"
    );
    assert_eq!(
        held(),
        sending,
        "an unstamped chat's Setup released a matching send"
    );
}
