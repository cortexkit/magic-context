use super::*;
use std::time::{Duration, Instant};

async fn until(reader: &AppRead, ready: impl Fn((usize, usize, usize, usize)) -> bool) {
    let mut last = (0, 0, 0, 0);
    for _ in 0..10_000 {
        last = reader.fit_stats().await;
        if ready(last) {
            return;
        }
    }
    panic!("fit queue did not reach the expected state: {last:?}");
}

fn rank_done(probe: &Probe) -> oneshot::Receiver<()> {
    let (done, finished) = oneshot::channel();
    assert!(probe.rank_done.lock().unwrap().replace(done).is_none());
    finished
}

fn hold_context(fixture: &Fixture) -> crate::context_db::ContextDb {
    // The module keeps its context writer open before it starts fit workers.
    // Keep it open here too, so two readers cannot race to recover the WAL index.
    crate::context_db::ContextDb::open(&fixture.dir.path().join("context.db")).unwrap()
}

#[tokio::test]
async fn a_rank_panic_refuses_all_attached_callers_and_two_panics_leave_the_lane_working() {
    let fixture = fit_fixture();
    let _context = hold_context(&fixture);
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    let kept = json!({"project":EMPTY});
    answer(&reader, kept.clone()).await;

    for request in [
        json!({"project":PROJECT}),
        json!({"project":PROJECT,"session":head()}),
    ] {
        let (entered, release) = hold(&probe.after_read);
        let (reply1, _caller1, mut first) = fit::Reply::pair();
        let (reply2, _caller2, mut second) = fit::Reply::pair();
        reader
            .tx
            .send(Command::Fit(request.clone(), reply1))
            .unwrap();
        entered.await.unwrap();
        reader.tx.send(Command::Fit(request, reply2)).unwrap();
        until(&reader, |stats| stats.3 == 2).await;

        probe.panic_rank.store(true, Ordering::SeqCst);
        let finished = rank_done(&probe);
        drop(release);
        finished.await.unwrap();
        for reply in [&mut first, &mut second] {
            assert_eq!(
                reply.try_recv().unwrap().unwrap_err(),
                pages::store_unavailable()
            );
        }
        assert_eq!(reader.fit_stats().await, (1, 0, 0, 0));
    }

    answer(&reader, kept).await;
    // Both ranking workers must still be able to take work at the same time.
    let (entered1, release1) = gate(&probe);
    let first = tokio::spawn({
        let reader = reader.clone();
        async move { fit_work(&reader, json!({"project":PROJECT})).await }
    });
    entered1.await.unwrap();
    let (entered2, release2) = gate(&probe);
    let second = tokio::spawn({
        let reader = reader.clone();
        async move { fit_work(&reader, json!({"project":PROJECT,"session":head()})).await }
    });
    entered2.await.unwrap();
    drop((release1, release2));
    for task in [first, second] {
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn a_page_panic_refuses_the_caller_and_leaves_the_ranking_usable() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let request = json!({"project":PROJECT});
    let initial = answer(&reader, request.clone()).await;
    let probe = reader.fit_probe(None).await;
    probe.panic_page.store(true, Ordering::SeqCst);
    assert_eq!(
        fit_work(&reader, request.clone()).await.unwrap_err(),
        pages::store_unavailable()
    );
    assert_eq!(answer(&reader, request).await, initial);
    assert_eq!(probe.builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fit_captures_project_membership_without_any_mailbox_sql() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    let fixture = fit_fixture();
    let store = fixture.dir.path().join("sessions.db");
    let context_db = fixture.dir.path().join("context.db");
    let writer = Connection::open(&store).unwrap();
    writer
        .execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<40000)
         INSERT INTO memory_contexts(runner,harness,session,context)
         SELECT 'test','opencode2','many-' || i,?1 FROM n",
            [serde_json::to_string(&context(PROJECT)).unwrap()],
        )
        .unwrap();

    let mut replica = super::super::tests::replica(Some(Connection::open(&context_db).unwrap()));
    replica.store = Some(Connection::open(&store).unwrap());
    replica.load_projects();
    replica.apps.attached = Some(sessions::Attachment {
        config: Arc::new(settings().into()),
        dreamer: None,
        gate: Arc::default(),
    });
    let newest = SessionRef::new("test", "opencode2", "just-seen");
    replica.session_seen(newest.clone(), PROJECT.into(), "".into(), "head".into());
    // Setup can save the memory context after the replica learns of the session.
    let mut saved = context(PROJECT);
    saved.workspace_id = None;
    writer
        .execute(
            "INSERT INTO memory_contexts(runner,harness,session,context) VALUES (?1,?2,?3,?4)",
            params![
                newest.runner,
                newest.harness,
                newest.session,
                serde_json::to_string(&saved).unwrap()
            ],
        )
        .unwrap();

    let statements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for conn in [
        replica.store.as_mut().unwrap(),
        replica.context.as_mut().unwrap(),
    ] {
        let count = statements.clone();
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |_: TraceEvent<'_>| {
                count.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
    }
    let lane = fit::Lane::new(Some(context_db), Some(store));
    lane.probe(Some(T as u64));
    for workspace in [None, Some(WORKSPACE)] {
        writer.execute(
            "UPDATE memory_contexts SET context=json_set(context,'$.workspace_id',?1) WHERE session=?2",
            params![workspace, newest.session],
        ).unwrap();
        let (reply, _caller, rx) = fit::Reply::pair();
        replica.fit(&json!({"project":PROJECT}), &lane, reply);
        assert_eq!(statements.load(Ordering::SeqCst), 0);
        let result = rx.await.unwrap().unwrap();
        assert_eq!(ids(&result, "shown").contains(&7), workspace.is_some());
    }
}

#[tokio::test]
async fn fit_refuses_a_store_error_during_the_newest_context_scan() {
    let fixture = fit_fixture();
    let writer = Connection::open(fixture.dir.path().join("sessions.db")).unwrap();
    let reader = app(&fixture, settings()).await;
    let request = json!({"project":PROJECT});
    assert!(ids(&answer(&reader, request.clone()).await, "shown").contains(&7));

    // The scan passes an unrelated row, then fails before it finds a member.
    writer
        .execute_batch(
            "ALTER TABLE memory_contexts RENAME TO saved_contexts;
             INSERT INTO saved_contexts VALUES ('test','opencode2','lookup-error','{}'),
                                               ('test','opencode2','not-a-member','{}');
             CREATE VIEW memory_contexts AS
               SELECT rowid, CASE WHEN session='lookup-error' THEN abs(-9223372036854775808)
                                  ELSE runner END AS runner, harness, session, context
                 FROM saved_contexts;",
        )
        .unwrap();
    assert_eq!(
        fit_when_ready(&reader, request).await.unwrap_err(),
        pages::store_unavailable()
    );
}

#[tokio::test]
async fn two_ranks_hold_a_third_but_not_a_kept_drag_or_parameter_refusals() {
    let fixture = fit_fixture();
    let _context = hold_context(&fixture);
    let reader = app(&fixture, settings()).await;
    let other = crate::route::Project {
        id: "third".into(),
        root: "".into(),
    };
    reader.session_seen(
        &SessionRef::new("test", "opencode2", "third"),
        &other,
        "head",
    );
    answer(&reader, json!({"project":EMPTY})).await;
    let probe = reader.fit_probe(None).await;

    let mut releases = Vec::new();
    let mut held = Vec::new();
    for request in [
        json!({"project":PROJECT}),
        json!({"project":PROJECT,"session":head()}),
    ] {
        let (entered, release) = gate(&probe);
        let (reply, caller, rx) = fit::Reply::pair();
        reader.tx.send(Command::Fit(request, reply)).unwrap();
        entered.await.unwrap();
        releases.push(release);
        held.push((caller, rx));
    }
    let (reply, _caller, mut third) = fit::Reply::pair();
    reader
        .tx
        .send(Command::Fit(json!({"project":other.id}), reply))
        .unwrap();
    until(&reader, |stats| stats == (1, 3, 1, 3)).await;

    let resolves = probe.settings_resolves.load(Ordering::SeqCst);
    assert_eq!(
        fit_when_ready(&reader, bad_budget()).await.unwrap_err(),
        invalid("budget_tokens")
    );
    assert_eq!(
        fit_when_ready(&reader, json!({"project":EMPTY,"limit":201}))
            .await
            .unwrap_err(),
        invalid("limit")
    );
    assert_eq!(
        fit_when_ready(&reader, json!({"project":EMPTY,"cursor":"mcc1.invalid"}))
            .await
            .unwrap_err(),
        pages::bad_cursor()
    );
    assert_eq!(probe.settings_resolves.load(Ordering::SeqCst), resolves);
    let kept = answer(&reader, json!({"project":EMPTY,"budget_tokens":900})).await;
    assert_eq!(kept["limit"]["tokens"], 900);
    assert_eq!(third.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    assert_eq!(probe.builds.load(Ordering::SeqCst), 3);

    drop(releases);
    for (_caller, rx) in held {
        rx.await.unwrap().unwrap();
    }
    assert_eq!(third.await.unwrap().unwrap()["project"], "third");
}

#[tokio::test]
async fn a_queued_rank_does_not_count_after_its_only_caller_times_out() {
    let fixture = fit_fixture();
    let _context = hold_context(&fixture);
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    let mut held = Vec::new();
    for request in [
        json!({"project":PROJECT}),
        json!({"project":PROJECT,"session":head()}),
    ] {
        let (entered, release) = gate(&probe);
        let (reply, caller, rx) = fit::Reply::pair();
        reader.tx.send(Command::Fit(request, reply)).unwrap();
        entered.await.unwrap();
        held.push((release, caller, rx));
    }

    let request = json!({"project":EMPTY});
    let queued = tokio::spawn({
        let (reader, request) = (reader.clone(), request.clone());
        async move { fit(&reader, request).await }
    });
    until(&reader, |stats| stats == (0, 3, 1, 3)).await;
    tokio::time::pause();
    tokio::time::advance(APP_READ_DEADLINE).await;
    assert_eq!(queued.await.unwrap().unwrap_err(), fit::pending());
    tokio::time::resume();
    assert_eq!(reader.fit_stats().await, (0, 3, 1, 2));

    for (release, _caller, rx) in held {
        drop(release);
        rx.await.unwrap().unwrap();
    }
    until(&reader, |stats| stats.1 == 0).await;
    assert_eq!(probe.builds.load(Ordering::SeqCst), 2);
    assert_eq!(answer(&reader, request).await["project"], EMPTY);
    assert_eq!(probe.builds.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_dirty_count_is_not_repeated_for_a_timed_out_caller() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    let (entered, release) = hold(&probe.after_read);
    let request = tokio::spawn({
        let reader = reader.clone();
        async move { fit(&reader, json!({"project":PROJECT})).await }
    });
    entered.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(APP_READ_DEADLINE).await;
    assert_eq!(request.await.unwrap().unwrap_err(), fit::pending());
    tokio::time::resume();

    fixture
        .context()
        .execute("UPDATE memories SET importance=70 WHERE id=3", [])
        .unwrap();
    reader.notifier().changed(Change::project_memories(PROJECT));
    assert_eq!(reader.fit_stats().await, (0, 1, 0, 0));
    let finished = rank_done(&probe);
    drop(release);
    finished.await.unwrap();
    assert_eq!(reader.fit_stats().await, (0, 0, 0, 0));
    assert_eq!(probe.builds.load(Ordering::SeqCst), 1);
}

fn set_keep_clock(probe: &Probe, at: Instant) {
    *probe.keep_time.lock().unwrap() = Some(at);
}

#[tokio::test]
async fn the_most_recently_read_ranking_survives_eviction() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    set_keep_clock(&probe, Instant::now());
    let first = answer(&reader, json!({"project":PROJECT,"limit":1})).await;
    let second = answer(
        &reader,
        json!({"project":PROJECT,"session":head(),"limit":1}),
    )
    .await;
    let first_cursor = json!({"project":PROJECT,"cursor":first["next"]});
    let second_cursor = json!({"project":PROJECT,"session":head(),"cursor":second["next"]});

    let page = answer(&reader, first_cursor.clone()).await;
    answer(&reader, json!({"project":EMPTY})).await;

    assert_eq!(answer(&reader, first_cursor).await, page);
    assert_eq!(
        fit_when_ready(&reader, second_cursor).await.unwrap_err(),
        pages::bad_cursor()
    );
    assert_eq!(probe.builds.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn successful_pages_extend_the_keep_but_not_past_ten_minutes() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    let start = Instant::now();
    set_keep_clock(&probe, start);
    let first = answer(&reader, json!({"project":PROJECT,"limit":1})).await;
    let request = json!({"project":PROJECT,"cursor":first["next"]});

    for seconds in (50..600).step_by(50).chain([599]) {
        set_keep_clock(&probe, start + Duration::from_secs(seconds));
        let page = answer(&reader, request.clone()).await;
        assert_eq!(page["as_of_ms"], first["as_of_ms"]);
    }
    set_keep_clock(&probe, start + Duration::from_secs(600));
    assert_eq!(
        fit_when_ready(&reader, request).await.unwrap_err(),
        pages::bad_cursor()
    );
    assert_eq!(probe.builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_cursor_survives_an_equal_recount_but_not_changed_text() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    let start = Instant::now();
    set_keep_clock(&probe, start);
    let request = json!({"project":PROJECT,"limit":1});
    let first = answer(&reader, request.clone()).await;
    let after = json!({"project":PROJECT,"cursor":first["next"]});
    let following = answer(&reader, after.clone()).await;

    set_keep_clock(&probe, start + Duration::from_secs(61));
    *probe.now.lock().unwrap() = Some(T as u64 + 61_000);
    let recounted = answer(&reader, request.clone()).await;
    assert_ne!(recounted["as_of_ms"], first["as_of_ms"]);
    assert_eq!(recounted["next"], first["next"]);
    let continued = answer(&reader, after.clone()).await;
    assert_eq!(continued["candidates"], following["candidates"]);

    // Keep length, rank, price, and state. The visible text still changed.
    fixture
        .context()
        .execute("UPDATE memories SET content='Small note' WHERE id=3", [])
        .unwrap();
    reader.notifier().changed(Change::project_memories(PROJECT));
    assert_eq!(
        fit_when_ready(&reader, after.clone()).await.unwrap_err(),
        pages::bad_cursor()
    );
    answer(&reader, request).await;
    assert_eq!(
        fit_when_ready(&reader, after).await.unwrap_err(),
        pages::bad_cursor()
    );
    assert_eq!(probe.builds.load(Ordering::SeqCst), 3);
}

async fn assert_cursor_isolated(
    change: &str,
    restore: &str,
    edit_expected: impl FnOnce(&mut Value),
) {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let full = json!({"project":PROJECT});
    let first_page = json!({"project":PROJECT,"limit":1});
    let original = answer(&reader, full.clone()).await;
    let original_cursor =
        json!({"project":PROJECT,"cursor":answer(&reader, first_page.clone()).await["next"]});
    let original_tail = answer(&reader, original_cursor.clone()).await;

    let write = |sql| {
        assert_eq!(fixture.context().execute(sql, []).unwrap(), 1);
        reader.notifier().changed(Change::project_memories(PROJECT));
    };
    write(change);
    let mut expected = original.clone();
    edit_expected(&mut expected);
    assert_eq!(answer(&reader, full.clone()).await, expected);
    let changed_cursor =
        json!({"project":PROJECT,"cursor":answer(&reader, first_page).await["next"]});
    answer(&reader, changed_cursor.clone()).await;
    assert_eq!(
        fit_when_ready(&reader, original_cursor.clone())
            .await
            .unwrap_err(),
        pages::bad_cursor()
    );

    write(restore);
    assert_eq!(answer(&reader, full).await, original);
    assert_eq!(answer(&reader, original_cursor).await, original_tail);
    assert_eq!(
        fit_when_ready(&reader, changed_cursor).await.unwrap_err(),
        pages::bad_cursor()
    );
}

fn first_large_candidate(reply: &mut Value) -> &mut Value {
    let candidate = reply["candidates"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["id"] == 1)
        .unwrap();
    assert_eq!(candidate["state"], "left_out");
    candidate
}

#[tokio::test]
async fn a_cursor_refuses_a_ranking_with_only_a_changed_id() {
    assert_cursor_isolated(
        "UPDATE memories SET id=9 WHERE id=1",
        "UPDATE memories SET id=1 WHERE id=9",
        |expected| first_large_candidate(expected)["id"] = json!(9),
    )
    .await;
}

#[tokio::test]
async fn a_cursor_refuses_a_ranking_with_only_a_changed_category() {
    assert_cursor_isolated(
        "UPDATE memories SET origin_category='PROJECT_RULES' WHERE id=1",
        "UPDATE memories SET origin_category='CONSTRAINTS' WHERE id=1",
        |expected| first_large_candidate(expected)["category"] = json!("PROJECT_RULES"),
    )
    .await;
}

#[tokio::test]
async fn a_cursor_refuses_a_ranking_with_only_a_changed_importance() {
    assert_cursor_isolated(
        "UPDATE memories SET importance=99 WHERE id=1",
        "UPDATE memories SET importance=100 WHERE id=1",
        |expected| first_large_candidate(expected)["importance"] = json!(99),
    )
    .await;
}

#[tokio::test]
async fn a_cursor_refuses_a_ranking_with_only_a_changed_hidden_count() {
    assert_cursor_isolated(
        "UPDATE memories SET owner_id='unrelated' WHERE id=5",
        &format!("UPDATE memories SET owner_id='{PROJECT}' WHERE id=5"),
        |expected| {
            expected["counts"]["hidden"] = json!(expected["counts"]["hidden"].as_u64().unwrap() - 1)
        },
    )
    .await;
}

#[tokio::test]
async fn fit_checks_cursor_shape_offset_filters_and_states() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};

    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let first = answer(&reader, json!({"project":PROJECT,"limit":2})).await;
    let cursor = first["next"].as_str().unwrap();
    let body: Value = serde_json::from_slice(
        &BASE64
            .decode(cursor.strip_prefix("mcc1.").unwrap())
            .unwrap(),
    )
    .unwrap();
    let encode = |body: Value| format!("mcc1.{}", BASE64.encode(body.to_string()));
    for (offset, should_work) in [
        (0, false),
        (-1, false),
        (1, true),
        (5, true),
        (6, false),
        (7, false),
    ] {
        let mut tampered = body.clone();
        tampered[2][0] = json!(offset);
        let actual = fit_when_ready(
            &reader,
            json!({"project":PROJECT,"cursor":encode(tampered)}),
        )
        .await;
        if should_work {
            let all = answer(&reader, json!({"project":PROJECT})).await;
            assert_eq!(
                actual.unwrap()["candidates"][0],
                all["candidates"][offset as usize]
            );
        } else {
            assert_eq!(actual.unwrap_err(), pages::bad_cursor());
        }
    }
    let mut wrong_read = body.clone();
    wrong_read[0] = json!("memories.page");
    let mut wrong_digest = body.clone();
    wrong_digest[2][1] = json!("0".repeat(64));
    let mut count_generation = body.clone();
    count_generation[2]
        .as_array_mut()
        .unwrap()
        .insert(1, json!(5));
    for params in [
        json!({"project":PROJECT,"cursor":encode(wrong_read)}),
        json!({"project":PROJECT,"cursor":encode(wrong_digest)}),
        json!({"project":PROJECT,"cursor":encode(count_generation)}),
        json!({"project":EMPTY,"cursor":cursor}),
        json!({"project":PROJECT,"budget_tokens":600,"cursor":cursor}),
        json!({"project":PROJECT,"session":head(),"cursor":cursor}),
    ] {
        assert_eq!(
            fit_when_ready(&reader, params.clone()).await.unwrap_err(),
            pages::bad_cursor(),
            "{params}"
        );
    }
    let mut no_mural = settings();
    no_mural.mural_enabled = false;
    attach(&reader, no_mural);
    assert_eq!(
        fit_when_ready(&reader, json!({"project":PROJECT,"cursor":cursor}))
            .await
            .unwrap_err(),
        pages::bad_cursor()
    );
}

#[tokio::test]
async fn candidate_text_matches_memory_content_and_sets_the_page_byte_cut() {
    let fixture = fit_fixture();
    let mut conn = fixture.context();
    let tx = conn.transaction().unwrap();
    tx.execute("DELETE FROM memories", []).unwrap();
    let tail = "a \"line\"\n".repeat(300);
    let content = |id| format!("Memory {id}:\n{tail}");
    for id in 1..=600 {
        insert(&tx, id, "project", PROJECT, "CONSTRAINTS", &content(id), T);
    }
    tx.commit().unwrap();
    let reader = app(&fixture, settings()).await;
    let memory_page = reader
        .read(
            "memories.page",
            json!({"level":"project","owner":PROJECT,"limit":1}),
        )
        .await
        .unwrap();
    let first_memory = &memory_page["memories"][0];
    let memory_id = first_memory["id"].as_i64().unwrap();
    let mut params = json!({"project":PROJECT});
    let mut seen = Vec::new();
    let mut short_page = false;
    loop {
        // 600 large memories: on a slow machine the first count can outlast
        // the read's deadline.
        let page = answer_when_ready(&reader, params.clone()).await;
        assert!(super::super::result_bytes(page.clone()).len() <= REPLY_BUDGET);
        let rows = page["candidates"].as_array().unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            let id = row["id"].as_i64().unwrap();
            assert_eq!(row["text"], content(id));
            if id == memory_id {
                assert_eq!(row["text"], first_memory["content"]);
            }
            seen.push(id);
        }
        if page["next"].is_null() {
            break;
        }
        short_page |= rows.len() < 200;
        assert!(seen.len() < 600);
        params["cursor"] = page["next"].clone();
    }
    assert!(short_page, "the text must stop a page before the row limit");
    assert_eq!(seen, (1..=600).collect::<Vec<_>>());
}

#[tokio::test]
async fn two_memory_packs_do_not_share_a_ranking() {
    let fixture = fit_fixture();
    let rows = fixture.context();
    rows.execute("DELETE FROM memories", []).unwrap();
    let old = T - crate::head_memories::HALF_LIFE_MS * 10;
    insert(
        &rows,
        1,
        "project",
        PROJECT,
        "CONSTRAINTS",
        "Old constraint",
        old,
    );
    insert(
        &rows,
        2,
        "project",
        PROJECT,
        "CONSTRAINTS",
        "New constraint",
        T,
    );
    rows.execute("UPDATE memories SET importance=90 WHERE id=1", [])
        .unwrap();
    let store = Store::open(&fixture.dir.path().join("sessions.db")).unwrap();
    let second = SessionRef::new(head().runner, head().harness, "s-base-pack");
    save_head_for(&store, &second, true);
    for (session, pack) in [
        (head(), "@cortexkit/memory-swe"),
        (second.clone(), "@cortexkit/memory-base"),
    ] {
        let mut ctx = context(PROJECT);
        ctx.profile.name = Some(pack.into());
        let sql = Connection::open(fixture.dir.path().join("sessions.db")).unwrap();
        sql.execute(
            "INSERT INTO memory_contexts(runner,harness,session,context) VALUES (?1,?2,?3,?4)
             ON CONFLICT(runner,harness,session) DO UPDATE SET context=excluded.context",
            params![
                session.runner,
                session.harness,
                session.session,
                serde_json::to_string(&ctx).unwrap()
            ],
        )
        .unwrap();
    }
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    for (session, ids) in [
        (head(), [2, 1]),
        (second.clone(), [1, 2]),
        (head(), [2, 1]),
        (second, [1, 2]),
    ] {
        let response = answer(&reader, json!({"project":PROJECT,"session":session})).await;
        assert_eq!(super::ids(&response, "shown"), ids);
    }
    assert_eq!(probe.builds.load(Ordering::SeqCst), 2);
}
