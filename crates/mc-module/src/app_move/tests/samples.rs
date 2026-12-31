use super::*;

const PREVIEW: &str = include_str!("../../../testdata/mc-app-move-v1/preview.json");
const RECORDINGS: &str = include_str!("../../../testdata/mc-app-move-v1/recorded.json");

#[test]
fn move_examples_have_current_checksums() {
    use sha2::{Digest, Sha256};
    let readme = include_str!("../../../testdata/mc-app-move-v1/README.md");
    let sums = [
        ("README.md", readme),
        ("preview.json", PREVIEW),
        ("recorded.json", RECORDINGS),
    ]
    .into_iter()
    .map(|(name, body)| format!("{:x}  {name}\n", Sha256::digest(body)))
    .collect::<String>();
    assert_eq!(
        sums,
        include_str!("../../../testdata/mc-app-move-v1/SHA256SUMS")
    );
}

#[test]
fn move_preview_examples_decode_with_the_real_wire_types() {
    let examples: BTreeMap<String, Value> = serde_json::from_str(PREVIEW).unwrap();
    assert_eq!(examples.len(), 26);
    for (name, value) in examples {
        if name.ends_with(".request.json") {
            super::super::wire::Request::decode(&serde_json::to_vec(&value).unwrap()).unwrap();
        } else if name.starts_with("refusal.") {
            serde_json::from_value::<super::super::wire::Problem>(value["error"].clone()).unwrap();
        } else if name == "report.reply.json" {
            serde_json::from_value::<super::super::wire::Report>(value).unwrap();
        } else {
            serde_json::from_value::<super::super::wire::Status>(value["move"].clone()).unwrap();
        }
    }
}

fn refusal(error: Refusal) -> Value {
    json!({"error": super::super::wire::Problem::from(error)})
}

fn stable(mut value: Value) -> Value {
    if let Some(record) = value.get_mut("move").and_then(Value::as_object_mut) {
        record.insert("started_at_ms".into(), json!(1798560000000_i64));
        if let Some(checked) = record.get_mut("checked_at_ms") {
            *checked = json!(1798560001000_i64);
        }
        if let Some(went_back) = record.get_mut("went_back_at_ms") {
            *went_back = json!(1798560002000_i64);
        }
        record.get_mut("old_store").unwrap()["bytes"] = json!(1024 * 1024);
    }
    value
}

async fn record_settings(samples: &mut BTreeMap<&str, Value>) {
    let f = Fixture::new();
    let (engine, user) = settings::engine(&f);
    let apps = ["opencode2", "pi"];
    samples.insert(
        "settings.none",
        settings::settings(&engine, &apps, None).await,
    );
    settings::write(&user, "{\"enabled\":");
    let mut unreadable = settings::settings(&engine, &apps, None).await;
    assert_eq!(unreadable["unreadable"]["file"], json!(user));
    unreadable["unreadable"]["file"] = json!("/synthetic/config/cortexkit/magic-context.jsonc");
    samples.insert("settings.unreadable", unreadable);
    settings::write(
        &user,
        r#"{"historian":{"pi":{"model":"studio/review-small"}}}"#,
    );
    samples.insert(
        "settings.before",
        settings::settings(&engine, &apps, None).await,
    );

    let old = f.legacy();
    f.seed_one(&old, "0000000000000001", 1);
    drop(old);
    let folder = f.dir.path().join("0000000000000001");
    settings::write(
        &settings::project_file(&folder),
        r#"{"dreamer":{"pi":{"model":"studio/nightly"}}}"#,
    );
    start(&engine).await;
    samples.insert(
        "refusal.settings_not_ready",
        refusal(
            request(&engine, "settings", json!({"apps":apps,"move_id":ID}))
                .await
                .unwrap_err(),
        ),
    );
    assert_eq!(run(&engine).await["state"], "ready");
    let mut ready = settings::settings(&engine, &apps, Some(ID)).await;
    assert_eq!(ready["projects"][0]["folders"], json!([folder]));
    ready["projects"][0]["folders"] = json!(["/synthetic/clockwork"]);
    samples.insert("settings.ready", ready);

    std::fs::remove_file(user).unwrap();
    settings::write(
        &f.dir.path().join("xdg/opencode/magic-context.json"),
        r#"{"enabled":true,"historian":{"opencode":{"model":"studio/oc-summary"}}}"#,
    );
    settings::write(
        &f.dir.path().join(".pi/agent/magic-context.jsonc"),
        r#"{"enabled":false,"historian":{"pi":{"model":"studio/pi-summary"}}}"#,
    );
    samples.insert(
        "settings.legacy_conflict",
        settings::settings(&engine, &apps, None).await,
    );
}

#[tokio::test]
async fn move_records_the_handlers_replies_and_refusals() {
    let mut samples = BTreeMap::new();
    record_settings(&mut samples).await;
    let f = Fixture::new();
    let engine = f.engine();
    let start_params = json!({"move_id":ID,"apps":["opencode2","pi"]});
    samples.insert(
        "refusal.no_old_store",
        refusal(
            request(&engine, "start", start_params.clone())
                .await
                .unwrap_err(),
        ),
    );
    samples.insert(
        "refusal.unknown_move",
        refusal(
            request(&engine, "status", json!({"move_id":"unknown"}))
                .await
                .unwrap_err(),
        ),
    );
    std::fs::write(&f.old, b"This is not a database.").unwrap();
    samples.insert(
        "refusal.old_store_damaged",
        refusal(
            request(&engine, "start", start_params.clone())
                .await
                .unwrap_err(),
        ),
    );
    std::fs::remove_file(&f.old).unwrap();
    Connection::open(&f.old).unwrap().execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY); INSERT INTO schema_migrations VALUES(88);").unwrap();
    samples.insert(
        "refusal.old_store_too_old",
        refusal(
            request(&engine, "start", start_params.clone())
                .await
                .unwrap_err(),
        ),
    );
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM app_moves"), 0);
    std::fs::remove_file(&f.old).unwrap();
    let old = f.legacy();
    let key = f.seed_one(&old, "managed", 1);
    let active = f.dir.path().join("managed");
    f.bind(&old, "pi", "already-open", &active, &key);
    old.execute(
        "INSERT INTO session_meta(session_id,harness,is_subagent) VALUES ('old-chat','pi',0)",
        [],
    )
    .unwrap();
    drop(old);
    let lists = lists::SealedList::default();
    *f.fake.personal.lock().unwrap() = Some(Arc::new(move |method, params| {
        if method == personal::CHAT_LIST && params["source"]["session"] == "already-open" {
            return Err(ClientError::refused(
                "already_open",
                "The new plugin already opened this chat.",
            ));
        }
        lists.answer(method, params, |_, _| {
            (
                active.to_string_lossy().into(),
                vec![json!({"entry":1,"mid":"m1","pi":{"type":"message","role":"user"}})],
            )
        })
    }));
    let mut no_room = Engine::new(f.db.clone(), f.store.clone(), f.old.clone(), f.fake.clone());
    no_room.free_bytes = |_| Ok(0);
    let mut disk = refusal(
        request(&Arc::new(no_room), "start", start_params.clone())
            .await
            .unwrap_err(),
    );
    disk["error"]["detail"]["needs_bytes"] = json!(2 * 1024 * 1024);
    samples.insert("refusal.disk_full", disk);

    samples.insert("start", stable(start(&engine).await));
    let went_back = |engine| {
        request(
            engine,
            "went_back",
            json!({"move_id":ID,"apps":["pi","opencode2"]}),
        )
    };
    samples.insert(
        "refusal.not_switched",
        refusal(went_back(&engine).await.unwrap_err()),
    );
    samples.insert("status.copying_store", stable(ask(&engine, "status").await));
    let conflict = request(&engine, "start", json!({"move_id":ID,"apps":["pi"]}))
        .await
        .unwrap_err();
    samples.insert("refusal.request_conflict", refusal(conflict));
    let other = request(&engine, "start", json!({"move_id":"other","apps":["pi"]}))
        .await
        .unwrap_err();
    samples.insert("refusal.other_move", refusal(other));
    advance_to(&f, &engine, "projects").await;
    samples.insert("status.projects", stable(ask(&engine, "status").await));
    advance_to(&f, &engine, "chats").await;
    samples.insert("status.chats", stable(ask(&engine, "status").await));
    let ready = run(&engine).await;
    assert_eq!(ready["state"], "ready", "{ready}");
    samples.insert("status.ready", stable(json!({"move":ready})));
    let report = ask(&engine, "report").await;
    assert_eq!(report["left"].as_array().unwrap().len(), 2);
    let mut report = report;
    for item in report["left"].as_array_mut().unwrap() {
        if item["folder"].is_string() {
            item["folder"] = json!("/synthetic/managed");
        }
    }
    samples.insert("report", report);
    samples.insert(
        "look_again.unchanged",
        stable(ask(&engine, "look_again").await),
    );
    let checked = run(&engine).await;
    assert_eq!(checked["state"], "ready", "{checked}");
    samples.insert("status.rechecked", stable(json!({"move":checked})));
    let old = Connection::open(&f.old).unwrap();
    memory(&old, 2, &key, "A later fact", "active");
    drop(old);
    samples.insert(
        "look_again.changed",
        stable(ask(&engine, "look_again").await),
    );
    let changed = run(&engine).await;
    assert_eq!(changed["state"], "ready");
    samples.insert("status.changed", stable(json!({"move":changed})));
    samples.insert(
        "refusal.look_again_first",
        refusal(
            request(&engine, "switched", json!({"move_id":ID}))
                .await
                .unwrap_err(),
        ),
    );
    assert_eq!(ask(&engine, "look_again").await["move"]["state"], "running");
    assert!(run(&engine).await["checked_at_ms"].is_u64());
    samples.insert("switched", stable(ask(&engine, "switched").await));
    samples.insert(
        "refusal.already_switched",
        refusal(
            request(&engine, "give_up", json!({"move_id":ID}))
                .await
                .unwrap_err(),
        ),
    );

    samples.insert("went_back", stable(went_back(&engine).await.unwrap()));
    samples.insert("went_back.again", stable(went_back(&engine).await.unwrap()));
    samples.insert(
        "went_back.no_move",
        request(
            &Fixture::new().engine(),
            "went_back",
            json!({"apps":["pi"]}),
        )
        .await
        .unwrap(),
    );

    f.dest().execute("UPDATE memories SET content='Reworded by CortexKit', revision=revision+1 WHERE content='managed'", []).unwrap();
    let old = Connection::open(&f.old).unwrap();
    old.execute(
        "UPDATE memories SET content='Reworded by the old plugin', revision=revision+1 WHERE id=1",
        [],
    )
    .unwrap();
    drop(old);
    let second = "mv_second";
    request(
        &engine,
        "start",
        json!({"move_id":second,"apps":["opencode2","pi"]}),
    )
    .await
    .unwrap();
    engine.resume().await;
    let status = request(&engine, "status", json!({"move_id":second}))
        .await
        .unwrap();
    assert_eq!(status["move"]["state"], "ready", "{status}");
    assert!(
        status["move"]["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"reason":"changed_in_both","kind":"memory","count":1})),
        "{status}"
    );
    samples.insert("status.second_move", stable(status));

    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    let (page, size): (i64, i64) = old.query_row(
        "SELECT rootpage,(SELECT page_size FROM pragma_page_size) FROM sqlite_schema WHERE name='memories'", [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap();
    drop(old);
    let clean = std::fs::read(&f.old).unwrap();
    let mut damaged = clean.clone();
    damaged[((page - 1) * size) as usize] = 0xff;
    std::fs::write(&f.old, damaged).unwrap();
    let engine = f.engine();
    samples.insert(
        "start.after_switch",
        stable(request_after_switch(&engine).await),
    );
    let failed = run(&engine).await;
    assert_eq!(failed["problem"]["code"], "old_store_damaged", "{failed}");
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM memories"), 0);
    samples.insert("status.failed", stable(json!({"move":failed})));
    std::fs::write(&f.old, clean).unwrap();
    request_after_switch(&engine).await;
    advance_to(&f, &engine, "checking").await;
    f.dest()
        .execute("DELETE FROM memories WHERE content='managed'", [])
        .unwrap();
    let unexplained = run(&engine).await;
    assert_eq!(
        unexplained["problem"]["code"], "account_open",
        "{unexplained}"
    );
    samples.insert("status.unexplained", stable(json!({"move":unexplained})));
    samples.insert("give_up.running", stable(ask(&engine, "give_up").await));
    samples.insert("give_up.done", stable(json!({"move":run(&engine).await})));

    let contents = format!("{}\n", serde_json::to_string_pretty(&samples).unwrap());
    if let Some(path) = std::env::var_os("MC_APP_MOVE_SAMPLES_OUT") {
        std::fs::write(path, contents).unwrap();
    } else {
        assert_eq!(contents, RECORDINGS);
    }
}
