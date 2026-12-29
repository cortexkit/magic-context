use super::*;

const TARGET: &str = "own-opencode2-sample";

fn target() -> SessionRef {
    SessionRef::new(personal::RUNNER, "opencode2", TARGET)
}

fn listing_update(f: &Fixture, ms: i64) {
    let mut chats = f.fake.chats.lock().unwrap();
    let row = chats
        .get_mut("opencode2")
        .unwrap()
        .iter_mut()
        .find(|row| row["session"] == "sample")
        .unwrap();
    row["updated_at_ms"] = json!(ms);
}

fn folder_text(folder: &Path) -> String {
    folder.to_str().unwrap().into()
}

fn assert_unreadable(result: &Value, report: &Value, detail: &str) {
    assert_eq!(result["state"], "ready", "{result}");
    assert_eq!(tally(result, "chat"), (1, 0, 1));
    assert!(
        report["left"].as_array().unwrap().iter().any(|entry| {
            entry["kind"] == "chat"
                && entry["reason"] == "cannot_read"
                && entry["detail_code"] == detail
        }),
        "{report}"
    );
}

#[tokio::test]
async fn setup_arriving_with_the_replacement_list_keeps_the_opened_chat() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "Summary before opening",
    );
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| (folder_text(&folder), numbered(3)))
    });
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    let original = count(
        &f.dest(),
        "SELECT id FROM compartments WHERE session_id='own-opencode2-sample'",
    );
    let mut live = f.store.read_state(&target()).unwrap().unwrap();
    live.setup_scope = Some(Default::default());
    live.version = 42;
    let store = f.store.clone();
    let saved = live.clone();
    responder(&f, move |lists, method, params| {
        let reply = lists.answer(method, params, |_, _| (String::new(), numbered(4)))?;
        if method == crate::harness_switch::list::LIST_PAGE {
            // Setup wins while the mover reads the list, before it can
            // replace the rows of the chat that just opened.
            assert!(store
                .read_state(&target())
                .unwrap()
                .unwrap()
                .setup_scope
                .is_none());
            store.save(&target(), &saved).unwrap();
        }
        Ok(reply)
    });
    listing_update(&f, 3);
    ask(&engine, "look_again").await;
    let result = run(&engine).await;
    assert_eq!(result["state"], "ready", "{result}");
    assert!(result["left"]
        .as_array()
        .unwrap()
        .contains(&json!({"kind":"chat","reason":"already_open","count":1})));
    assert_eq!(f.store.read_state(&target()).unwrap().unwrap(), live);
    assert_eq!(
        count(
            &f.dest(),
            "SELECT id FROM compartments WHERE session_id='own-opencode2-sample'"
        ),
        original
    );
}

#[tokio::test]
async fn list_parts_must_reach_the_advertised_highest_number() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    drop(old);
    responder(&f, move |lists, method, params| {
        let reply = lists.answer(method, params, |_, _| (folder_text(&folder), numbered(2)))?;
        Ok(if method == personal::CHAT_LIST {
            lists.edit(&reply, |result, _| result["tag_highest"] = json!(1))
        } else {
            reply
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let result = run(&engine).await;
    assert_unreadable(&result, &ask(&engine, "report").await, "numbers_mismatch");
    assert!(f.store.read_state(&target()).unwrap().is_none());
}

#[tokio::test]
async fn a_list_boundary_after_the_validated_cut_is_retried_with_parts() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    // The old index proves the summary names a message that the app lists
    // without an entry number. Its text moves without cutting earlier entries.
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (3, "empty"),
        (3, "empty"),
        "Detached summary",
    );
    old.execute("INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at) VALUES ('sample','opencode2','empty',3,'synthetic','empty','user',1)", []).unwrap();
    tag(
        &old,
        "opencode2",
        "sample",
        10,
        "text",
        "m2:p0",
        None,
        "dropped",
        Some("full"),
    );
    drop(old);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    responder(&f, move |lists, method, params| {
        if method == personal::CHAT_LIST {
            seen.lock().unwrap().push(params["parts_from"].clone());
        }
        lists.answer(method, params, |_, _| (folder_text(&folder), vec![
            json!({"entry":1,"mid":"m1"}),
            json!({"entry":2,"mid":"m2","parts":[{"part":"m2:0","kind":"text","edit_id":"text"}],"numbers":[{"part":0,"number":11}]}),
            json!({"mid":"empty"}),
            json!({"entry":3,"mid":"m3"}),
        ]))
    });
    let engine = f.engine();
    start(&engine).await;
    let result = run(&engine).await;
    assert_eq!(result["state"], "ready", "{result}");
    assert_eq!(tally(&result, "summary"), (1, 1, 0));
    let state = f.store.read_state(&target()).unwrap().unwrap();
    assert!(state.cut.is_none());
    let edits = state.prepared_view.unwrap().ops;
    assert!(edits.iter().any(|op| matches!(op, EditOp::Drop { mid, part: Some(part) } if mid == "m2" && part == "text")), "lost the drop from the omitted prefix: {edits:?}");
    assert_eq!(*calls.lock().unwrap(), [json!("empty"), Value::Null]);
}

#[tokio::test]
async fn relisting_a_half_cleared_chat_does_not_send_its_old_version() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "Summary to restore",
    );
    old.execute("INSERT INTO notes(session_id,harness,type,content,created_at,updated_at) VALUES ('sample','opencode2','session','Note',1,1)", []).unwrap();
    drop(old);
    let path = folder.clone();
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| (folder_text(&path), numbered(3)))
    });
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    f.dest().execute_batch("CREATE TRIGGER stop_clear BEFORE DELETE ON notes WHEN OLD.session_id='own-opencode2-sample' BEGIN SELECT RAISE(ABORT,'interrupted'); END;").unwrap();
    listing_update(&f, 3);
    responder(&f, |_, method, _| {
        assert_eq!(method, personal::CHAT_LIST);
        Err(ClientError::refused(
            "not_in_app",
            "The app did not find the chat in this request.",
        ))
    });
    ask(&engine, "look_again").await;
    assert_eq!(run(&engine).await["state"], "failed");
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM app_move_units WHERE kind='chat' AND state='copying' AND saved_result IS NOT NULL"), 1);
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM compartments"), 0);
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM notes"), 1);
    drop(engine);
    f.dest().execute_batch("DROP TRIGGER stop_clear;").unwrap();

    // The restart re-lists because a different unit changed in the old
    // store. The app again lists this chat, still at the original version.
    let old = Connection::open(&f.old).unwrap();
    old.execute("INSERT INTO user_memories(content,promoted_at,created_at,updated_at) VALUES ('Unrelated note',1,1,1)", []).unwrap();
    drop(old);
    listing_update(&f, 4);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    responder(&f, move |lists, method, params| {
        if method == personal::CHAT_LIST {
            seen.lock().unwrap().push(params["known_version"].clone());
        }
        lists.answer(method, params, |_, _| (folder_text(&folder), numbered(3)))
    });
    let engine = f.engine();
    start(&engine).await;
    let result = run(&engine).await;
    assert_eq!(result["state"], "ready", "{result}");
    assert_eq!(tally(&result, "summary"), (1, 1, 0));
    assert_eq!(tally(&result, "note"), (1, 1, 0));
    assert_eq!(*requests.lock().unwrap(), [Value::Null]);
}

#[tokio::test]
async fn a_full_pi_list_still_needs_every_journal_kind_without_saved_summaries() {
    let f = Fixture::new();
    let old = f.legacy();
    let folder = f.folder("pi-no-kind");
    f.bind(&old, "pi", "sample", &folder, &directory_key(&folder));
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            let rows = vec![
                json!({"entry":1,"mid":"m1","pi":{"type":"message","role":"user"}}),
                json!({"entry":2,"mid":"m2"}),
            ];
            (folder_text(&folder), rows)
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let result = run(&engine).await;
    assert_unreadable(&result, &ask(&engine, "report").await, "list_mismatch");
    assert!(f
        .store
        .read_state(&SessionRef::new(personal::RUNNER, "pi", "own-pi-sample"))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_vanished_chat_loses_its_copied_rows_with_or_without_an_old_store_identity() {
    for remove_old in [false, true] {
        let f = Fixture::new();
        let (old, folder) = one_chat(&f);
        summary(
            &old,
            "opencode2",
            "sample",
            1,
            (1, "m1"),
            (1, "m1"),
            "Summary before the chat vanished",
        );
        drop(old);
        responder(&f, move |lists, method, params| {
            lists.answer(method, params, |_, _| (folder_text(&folder), numbered(3)))
        });
        let engine = f.engine();
        start(&engine).await;
        assert_eq!(run(&engine).await["state"], "ready");
        assert!(f.store.read_state(&target()).unwrap().is_some());
        assert_eq!(count(&f.dest(), "SELECT count(*) FROM compartments"), 1);
        f.fake
            .chats
            .lock()
            .unwrap()
            .get_mut("opencode2")
            .unwrap()
            .clear();
        if remove_old {
            Connection::open(&f.old)
                .unwrap()
                .execute_batch("DELETE FROM compartments; DELETE FROM session_projects;")
                .unwrap();
        }
        responder(&f, |_, method, _| {
            panic!("a list is not needed for a vanished chat: {method}")
        });
        ask(&engine, "look_again").await;
        let status = run(&engine).await;
        assert_eq!(status["state"], "ready", "{status}");
        assert_eq!(
            tally(&status, "summary"),
            if remove_old { (0, 0, 0) } else { (1, 0, 1) }
        );
        if !remove_old {
            assert!(status["left"]
                .as_array()
                .unwrap()
                .contains(&json!({"kind":"chat","reason":"not_in_app","count":1})));
        }
        assert_eq!(
            count(&f.dest(), "SELECT count(*) FROM compartments"),
            0,
            "remove_old={remove_old}"
        );
        assert_eq!(count(&f.dest(), "SELECT count(*) FROM session_projects"), 0);
        assert!(f.store.read_state(&target()).unwrap().is_none());
        assert!(status.get("checked_at_ms").is_none());
        ask(&engine, "look_again").await;
        assert!(run(&engine).await["checked_at_ms"].is_u64());
    }
}

#[tokio::test]
async fn sealed_list_and_receipt_cannot_agree_on_the_wrong_tag_floor() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    tag(
        &old,
        "opencode2",
        "sample",
        10,
        "text",
        "m1:p0",
        None,
        "active",
        None,
    );
    drop(old);
    responder(&f, move |lists, method, params| {
        let reply = lists.answer(method, params, |_, _| (folder_text(&folder), numbered(2)))?;
        Ok(if method == personal::CHAT_LIST {
            assert_eq!(params["tag_floor"], 10);
            lists.edit(&reply, |result, list| {
                result["tag_floor"] = json!(9);
                list["tag_floor"] = json!(9);
            })
        } else {
            reply
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let result = run(&engine).await;
    assert_unreadable(&result, &ask(&engine, "report").await, "list_mismatch");
    assert!(f.store.read_state(&target()).unwrap().is_none());
}

#[tokio::test]
async fn an_unnumbered_part_descriptor_is_not_allowed_in_the_partless_prefix() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (2, "m2"),
        "Summary through the boundary",
    );
    drop(old);
    responder(&f, move |lists, method, params| {
        let reply = lists.answer(method, params, |_, _| (folder_text(&folder), numbered(3)))?;
        Ok(if method == personal::CHAT_LIST {
            assert_eq!(params["parts_from"], "m2");
            lists.edit(&reply, |_, list| {
                list["messages"][0]["parts"] =
                    json!([{"part":"m1:0","kind":"text","edit_id":"text"}]);
            })
        } else {
            reply
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let result = run(&engine).await;
    assert_unreadable(&result, &ask(&engine, "report").await, "list_mismatch");
    assert!(f.store.read_state(&target()).unwrap().is_none());
}

#[tokio::test]
async fn an_extra_destination_summary_keeps_the_account_open() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "The only old summary",
    );
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| (folder_text(&folder), numbered(3)))
    });
    let engine = f.engine();
    start(&engine).await;
    advance_to(&f, &engine, "checking").await;
    summary(
        &f.dest(),
        "opencode2",
        TARGET,
        2,
        (2, "m2"),
        (3, "m3"),
        "Extra summary in the destination",
    );
    let result = run(&engine).await;
    assert_eq!(tally(&result, "summary"), (1, 2, 0));
    assert_eq!(result["state"], "failed", "{result}");
    assert_eq!(result["problem"]["code"], "account_open");
}

#[tokio::test]
async fn give_up_does_not_offer_a_project_whose_only_occupant_is_an_opened_chat() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| (folder_text(&folder), numbered(2)))
    });
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    assert!(f.fake.created.lock().unwrap().contains("pj-sample"));
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM memories WHERE owner_id='pj-sample'"
        ),
        0
    );
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM notes WHERE project_path='pj-sample'"
        ),
        0
    );
    let mut opened = f.store.read_state(&target()).unwrap().unwrap();
    opened.setup_scope = Some(Default::default());
    f.store.save(&target(), &opened).unwrap();
    ask(&engine, "give_up").await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "given_up", "{status}");
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM session_projects WHERE project_path='pj-sample' AND session_id='own-opencode2-sample'"), 1);
    assert!(f.fake.removed.lock().unwrap().is_empty());
    assert!(status["left"]
        .as_array()
        .unwrap()
        .contains(&json!({"kind":"project","reason":"changed_since","count":1})));
}

#[tokio::test]
async fn an_app_only_undo_needs_another_clean_look_even_after_restart() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (2, "m2"),
        "A summary the app will undo",
    );
    drop(old);
    let undo = Arc::new(AtomicBool::new(false));
    let changed = undo.clone();
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            let mut rows = numbered(3);
            if changed.load(Ordering::SeqCst) {
                rows[1]["mid"] = json!("m2-after-undo");
            }
            (folder_text(&folder), rows)
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let first = run(&engine).await;
    assert_eq!(first["state"], "ready");
    assert!(first.get("checked_at_ms").is_none());

    let before = crate::app_move::source::fingerprint(&f.old).unwrap();
    undo.store(true, Ordering::SeqCst);
    listing_update(&f, 3);
    assert_eq!(ask(&engine, "look_again").await["move"]["state"], "running");
    advance_to(&f, &engine, "checking").await;
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM compartments"), 0);
    drop(engine);
    let engine = f.engine();
    let changed = run(&engine).await;
    assert_eq!(
        crate::app_move::source::fingerprint(&f.old).unwrap(),
        before
    );
    assert_eq!(changed["state"], "ready");
    assert_eq!(tally(&changed, "summary"), (1, 0, 1));
    assert!(changed.get("checked_at_ms").is_none());
    assert_eq!(
        request(&engine, "switched", json!({"move_id":ID}))
            .await
            .unwrap_err()
            .code,
        "not_ready"
    );

    assert_eq!(ask(&engine, "look_again").await["move"]["state"], "running");
    let checked = run(&engine).await;
    assert_eq!(checked["state"], "ready");
    assert!(checked["checked_at_ms"].is_u64());

    let again = ask(&engine, "look_again").await;
    assert_eq!(again["move"]["state"], "running");
    assert!(again["move"].get("checked_at_ms").is_none());
    drop(engine);
    let engine = f.engine();
    assert!(run(&engine).await["checked_at_ms"].is_u64());
    assert_eq!(ask(&engine, "switched").await["move"]["state"], "switched");
}
