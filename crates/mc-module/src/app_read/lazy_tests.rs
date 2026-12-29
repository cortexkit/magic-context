use super::*;
use std::time::{Duration, Instant};

fn saved(store: &crate::store::Store, name: &str) -> Snapshot {
    let mut snapshot = super::tests::fixture();
    snapshot.key.session = name.into();
    snapshot.decisions = vec![json!({"view_version":1,"at_ms":123,"reason":"saved decision"})];
    super::tests::save_fixture(store, &snapshot, None);
    // Its summary, in the `context.db` beside the store.
    let path = context_path(store);
    if !path.exists() {
        crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    }
    let context = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
    super::tests::insert_summary(&context, name, 1);
    snapshot
}

/// The `context.db` the sessions [`saved`] in `store` keep their summaries in.
fn context_path(store: &crate::store::Store) -> std::path::PathBuf {
    store.path.with_file_name("context.db")
}

fn cold(store: &crate::store::Store) -> Replica {
    let mut replica = super::tests::replica(None);
    replica.snapshots.clear();
    replica.store =
        Some(Connection::open_with_flags(&store.path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap());
    replica.context =
        Connection::open_with_flags(context_path(store), OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
    replica.load();
    replica
}

fn eager(store: &crate::store::Store) -> Replica {
    let mut replica = cold(store);
    for snapshot in persistence::load(replica.store.as_ref().unwrap()).unwrap() {
        replica.publish(snapshot);
    }
    replica
}

fn delta(snapshot: &Snapshot) -> Update {
    let mut message = (*snapshot.messages["m2"]).clone();
    let mut row = message.row.to_value("m2");
    row["state"] = json!("dropped");
    message.row = row.into();
    Update {
        key: snapshot.key.clone(),
        header: Arc::new(Header {
            base: snapshot.base,
            newest: snapshot.newest,
            ready: snapshot.ready,
            meta: json!({"changed":true}),
            breakdown: snapshot.breakdown.clone(),
            window: snapshot.window,
        }),
        rows: vec![("m2".into(), Arc::new(message))],
        reset_from: None,
        prune_before: None,
        summaries_changed: false,
        decisions: None,
        reverted: false,
        whole: false,
        head: Default::default(),
    }
}

fn requests(key: &SessionRef) -> Vec<(&'static str, Value)> {
    vec![
        ("session_data.read", json!({"session":key,"section":"meta"})),
        (
            "session_data.read",
            json!({"session":key,"section":"token_breakdown"}),
        ),
        (
            "context.states",
            json!({"session":key,"message_ids":["m1","m2","m3","missing"]}),
        ),
        (
            "context.compartment",
            json!({"session":key,"compartment_id":"1"}),
        ),
        (
            "context.cache_why",
            json!({"session":key,"producers":[{"producer_ref":"m2"}]}),
        ),
        ("context.head", json!({"session":key})),
        (
            "context.head_section",
            json!({"session":key,"view":7,"slot":"baseline","section":0,"part":"text","offset":0,"max_bytes":1024}),
        ),
    ]
}

fn same_reply(mut a: Value, mut b: Value, started: u64) {
    // The envelope timestamp describes when the response was made, not the
    // checkpoint. Its value advances even when two reads have the same version.
    for value in [&mut a, &mut b] {
        if let Some(at) = value.as_object_mut().unwrap().remove("as_of_ms") {
            assert!((started..=now_ms()).contains(&at.as_u64().unwrap()));
        }
    }
    assert_eq!(a, b);
}

fn same_reads(left: &mut Replica, right: &mut Replica, key: &SessionRef) {
    for (method, params) in requests(key) {
        let started = now_ms();
        let a = left.read(method, &params);
        let b = right.read(method, &params);
        match (a, b) {
            (Ok(a), Ok(b)) => {
                if a.get("version").is_some()
                    && matches!(method, "session_data.read" | "context.states")
                {
                    let mut params = params;
                    params["if_version"] = a["version"].clone();
                    same_reply(
                        left.read(method, &params).unwrap(),
                        right.read(method, &params).unwrap(),
                        started,
                    );
                }
                same_reply(a, b, started);
            }
            (Err(a), Err(b)) => assert_eq!(a.code, b.code, "{method}"),
            (a, b) => panic!("different results for {method}: {a:?} / {b:?}"),
        }
    }
}

#[test]
fn app_read_lazy_startup_and_reload_match_eager_answers() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "cold");
    let other = saved(&store, "untouched");
    let mut lazy = cold(&store);
    assert!(lazy.snapshots.is_empty());
    assert_eq!(lazy.cache.checkpoints.len(), 2);
    let mut eager = eager(&store);
    same_reads(&mut eager, &mut lazy, &snapshot.key);
    assert_eq!(lazy.cache.loads, 1);
    assert!(!lazy.snapshots.contains_key(&other.key));
    assert_eq!(lazy.snapshots[&snapshot.key].decisions, snapshot.decisions);
    lazy.evict_idle(Instant::now() + Duration::from_secs(61));
    assert!(lazy.snapshots.is_empty());
    same_reads(&mut eager, &mut lazy, &snapshot.key);
    assert_eq!(lazy.cache.loads, 2);
    let mut wrong = snapshot.key.clone();
    wrong.runner = "wrong".into();
    assert_eq!(
        lazy.read("context.head", &json!({"session":wrong}))
            .unwrap_err()
            .code,
        "session_runner_mismatch"
    );
    wrong.session = "unknown".into();
    assert_eq!(
        lazy.read("context.head", &json!({"session":wrong}))
            .unwrap_err()
            .code,
        "session_not_found"
    );
}

#[test]
fn app_read_lazy_write_before_read_merges_the_saved_checkpoint_like_eager() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "updated");
    for scenario in 0..4 {
        let mut lazy = cold(&store);
        let mut eager = eager(&store);
        let update = |scenario| {
            let mut update = delta(&snapshot);
            match scenario {
                1 => {
                    update.reset_from = Some(3);
                    update.reverted = true;
                }
                2 => update.prune_before = Some(2),
                3 => {
                    update.summaries_changed = true;
                    update.decisions = Some(Arc::new(vec![json!({"at_ms":456})]));
                }
                _ => {}
            }
            update
        };
        eager.update(update(scenario));
        lazy.update(update(scenario));
        assert_eq!(lazy.snapshots, eager.snapshots, "scenario {scenario}");
        same_reads(&mut eager, &mut lazy, &snapshot.key);
        if scenario == 0 {
            assert!(lazy.snapshots[&snapshot.key].messages.contains_key("m1"));
            assert_eq!(lazy.snapshots[&snapshot.key].decisions, snapshot.decisions);
            assert_eq!(
                lazy.snapshots[&snapshot.key].compartments,
                eager.snapshots[&snapshot.key].compartments
            );
        }
    }
}

#[test]
fn app_read_lazy_search_refuses_unloaded_cross_harness_collision() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "collision");
    let mut other = snapshot.clone();
    other.key.harness = "pi".into();
    store.save_app_snapshot(&other).unwrap();
    let mut lazy = cold(&store);
    // With no `context.db`, a search that passes the identity checks stops
    // at the missing message index, which tells the two refusals apart.
    lazy.context = None;
    let p = json!({"query":"hello","scope":{"session":snapshot.key}});
    assert_eq!(
        json!(lazy.read("context.search", &p).unwrap_err()),
        json!({"code":"session_ambiguous","message":"The message index has an ambiguous session id.",
               "detail":{"causes":[{"code":"chat_not_unique","group":"defect"}]}})
    );
    assert!(!lazy.snapshots.contains_key(&other.key));
    lazy.forget_session(&other.key, ForgetScope::Runner);
    assert!(!lazy.cache.checkpoints.contains(&other.key));
    assert_eq!(
        lazy.read("context.search", &p).unwrap_err().code,
        "store_unavailable"
    );
}

#[test]
fn app_read_lazy_eviction_bounds_idle_payloads_and_pins_live_updates() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshots: Vec<_> = (0..12).map(|n| saved(&store, &format!("s{n}"))).collect();
    let mut lazy = cold(&store);
    lazy.update(delta(&snapshots[0]));
    for snapshot in &snapshots[1..] {
        lazy.read(
            "context.states",
            &json!({"session":snapshot.key,"message_ids":["m2"]}),
        )
        .unwrap();
    }
    assert_eq!(lazy.snapshots.len(), 9);
    assert!(!lazy.snapshots.contains_key(&snapshots[1].key));
    lazy.evict_idle(Instant::now() + Duration::from_secs(61));
    assert_eq!(lazy.snapshots.len(), 1);
    assert_eq!(
        lazy.snapshots[&snapshots[0].key].messages["m2"]
            .row
            .to_value("m2")["state"],
        "dropped"
    );
    assert_eq!(lazy.cache.checkpoints.len(), 12);
    lazy.forget_session(&snapshots[0].key, ForgetScope::Runner);
    assert!(lazy.cache.active.is_empty());
    assert!(lazy.snapshots.is_empty());
}

/// The dates of a long chat's summaries take a second to look up, and one
/// thread answers every app read and starts every quiet chat's next job. So a
/// load and an added summary ask for none, and the read that shows a summary
/// asks for that one's two.
#[test]
fn app_read_lazy_summary_times_are_read_only_for_the_summary_that_is_shown() {
    use crate::sql_work::SqlWork;
    use cortexkit_role_compaction::{
        part::{Part, PartBody},
        read::{Entry, Role},
    };
    // The query for times in `sessions.db`, and the one in `mc.db`.
    const SAVED_TIMES: &str = "at_ms FROM app_read_message_index";
    const INDEXED_TIMES: &str = "message_history_source";

    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "many");
    let key = snapshot.key.clone();
    let mut context =
        crate::sqlite_checkpoint::open_context(&context_path(&store), Default::default()).unwrap();
    let save_times = |ordinals: std::ops::RangeInclusive<u64>| {
        let rows: Vec<_> = ordinals
            .map(|ordinal| IndexRow {
                mid: format!("p{ordinal}"),
                ordinal,
                at_ms: ordinal * 10,
            })
            .collect();
        store.save_app_index(&key, &rows, None).unwrap();
    };
    // Each summary after the fixture's one covers two messages.
    let add_summary = |context: &Connection, sequence: i64| {
        let (start, end) = (sequence * 2, sequence * 2 + 1);
        context
            .execute(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message,
                     start_message_id, end_message_id, title, content, created_at, harness)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'Work', 'A summary', 40, 'opencode2')",
                params![
                    key.session,
                    sequence,
                    start,
                    end,
                    format!("p{start}"),
                    format!("p{end}")
                ],
            )
            .unwrap();
    };
    // Half of the messages only the search index knows.
    save_times(4..=43);
    let entries: Vec<_> = (1..=83)
        .map(|ordinal| {
            Entry::new(
                ordinal,
                format!("p{ordinal}"),
                Role::Assistant,
                ordinal * 10,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: format!("message {ordinal}").into(),
                    },
                )],
            )
        })
        .collect();
    crate::search::messages::index(&mut context, &key.harness, &key.session, &entries).unwrap();
    for sequence in 2..=41 {
        add_summary(&context, sequence);
    }

    let mut replica = cold(&store);
    let saved_reads = SqlWork::watch(replica.store.as_mut().unwrap());
    let indexed_reads = SqlWork::watch(replica.context.as_mut().unwrap());
    let show = |replica: &mut Replica, sequence: u64| {
        let asked = json!({"session": key, "compartment_id": sequence.to_string()});
        let read = replica.read("context.compartment", &asked).unwrap();
        assert_eq!(
            [
                &read["compartment"]["first_at_ms"],
                &read["compartment"]["last_at_ms"]
            ],
            [sequence * 20, sequence * 20 + 10],
            "{read}"
        );
    };
    replica.ensure_loaded(&key).unwrap();
    assert_eq!(replica.snapshots[&key].compartments.len(), 41);
    let (loaded, looked_up) = (saved_reads.take(), indexed_reads.take());
    assert_eq!(loaded.running(SAVED_TIMES), 0, "{:?}", loaded.statements);
    assert_eq!(looked_up.running(INDEXED_TIMES), 0);

    // The saved index knows both messages of the first, the search index
    // alone those of the second.
    show(&mut replica, 2);
    let (loaded, looked_up) = (saved_reads.take(), indexed_reads.take());
    assert_eq!(loaded.running(SAVED_TIMES), 1, "{:?}", loaded.statements);
    assert_eq!(looked_up.running(INDEXED_TIMES), 0);
    show(&mut replica, 41);
    assert_eq!(saved_reads.take().running(SAVED_TIMES), 1);
    let looked_up = indexed_reads.take();
    assert_eq!(
        looked_up.running(INDEXED_TIMES),
        1,
        "{:?}",
        looked_up.statements
    );

    save_times(84..=85);
    add_summary(&context, 42);
    replica.update(Update {
        rows: Vec::new(),
        summaries_changed: true,
        ..delta(&snapshot)
    });
    assert_eq!(replica.snapshots[&key].compartments.len(), 42);
    assert_eq!(saved_reads.take().running(SAVED_TIMES), 0);
    assert_eq!(indexed_reads.take().running(INDEXED_TIMES), 0);
    show(&mut replica, 42);
}

async fn stats(app: &AppRead) -> (usize, usize) {
    let (tx, rx) = oneshot::channel();
    app.tx.send(Command::CacheStats(tx)).unwrap();
    rx.await.unwrap()
}

#[tokio::test]
async fn app_read_lazy_two_first_reads_load_one_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "concurrent");
    let app = AppRead::new(Some(store.path.clone()), Some(context_path(&store)));
    let p = json!({"session":snapshot.key,"message_ids":["m1","m2"]});
    let started = now_ms();
    let (left, right) = tokio::join!(
        app.read("context.states", p.clone()),
        app.read("context.states", p)
    );
    same_reply(left.unwrap(), right.unwrap(), started);
    assert_eq!(stats(&app).await, (1, 1));
}

/// An app that closed its page, or gave the read up, waits for nothing: the
/// chat is not loaded for it.
#[tokio::test]
async fn app_read_lazy_a_read_whose_caller_left_loads_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "left");
    let app = AppRead::new(Some(store.path.clone()), Some(context_path(&store)));
    let p = json!({"session":snapshot.key,"message_ids":["m1","m2"]});
    let running = app.gate_thread().await;
    let mut left = Box::pin(app.read("context.states", p.clone()));
    assert!(futures_util::poll!(&mut left).is_pending());
    drop(left);
    drop(running);
    assert_eq!(stats(&app).await, (0, 0));
    app.read("context.states", p).await.unwrap();
    assert_eq!(stats(&app).await, (1, 1));
}

#[tokio::test]
async fn app_read_lazy_load_racing_update_loses_no_saved_or_new_rows() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "race");
    let mut eager = eager(&store);
    let app = AppRead::new(Some(store.path.clone()), Some(context_path(&store)));
    let (started_tx, started_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    app.tx
        .send(Command::LoadGate(started_tx, resume_rx))
        .unwrap();
    let reader = app.clone();
    let p = json!({"session":snapshot.key,"message_ids":["m1","m2","m3"]});
    let read_params = p.clone();
    let started = now_ms();
    let first = tokio::spawn(async move { reader.read("context.states", read_params).await });
    tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
        .await
        .unwrap();
    app.update(delta(&snapshot));
    resume_tx.send(()).unwrap();
    same_reply(
        first.await.unwrap().unwrap(),
        eager.read("context.states", &p).unwrap(),
        started,
    );
    eager.update(delta(&snapshot));
    same_reply(
        app.read("context.states", p.clone()).await.unwrap(),
        eager.read("context.states", &p).unwrap(),
        started,
    );
    assert_eq!(stats(&app).await, (1, 1));
}

#[test]
fn app_read_lazy_active_head_keeps_view_and_as_of_identical() {
    use cortexkit_role_compaction::view::{Edit, View};
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "head");
    let mut lazy = cold(&store);
    let mut eager = eager(&store);
    for text in ["A preserved summary", "A newer summary"] {
        let view = View::seal(
            7,
            crate::summary::head::head_ops(
                &format!("<session-history>{text}</session-history>"),
                crate::summary::head::M1_EMPTY,
                None,
            )
            .into_iter()
            .map(|op| Edit::new(7, op))
            .collect(),
        );
        let mut state = head::ReadState::default();
        state.record(&view, None, "provider/model");
        state.confirm(7);
        let update = || {
            let mut update = delta(&snapshot);
            update.head = state.clone();
            update
        };
        eager.update(update());
        lazy.update(update());
        same_reads(&mut eager, &mut lazy, &snapshot.key);
        let params = json!({"session":snapshot.key});
        let a = eager.read("context.head", &params).unwrap();
        let b = lazy.read("context.head", &params).unwrap();
        assert_eq!(a["as_of"], b["as_of"]);
        assert_eq!(
            reply_bytes("context.head", a)
                .map(|v| v.len())
                .map_err(|r| r.code),
            reply_bytes("context.head", b)
                .map(|v| v.len())
                .map_err(|r| r.code)
        );
    }
}

/// A chat whose saved rows can't be read keeps none of its worker's changes:
/// it asks the worker once for all of its rows, and is read from those.
#[test]
fn app_read_lazy_failed_load_waits_for_the_whole_projection() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "retry");
    let conn = Connection::open(&store.path).unwrap();
    conn.execute(
        "UPDATE app_read_messages SET row=X'01' WHERE message_id='m1'",
        [],
    )
    .unwrap();
    let mut lazy = cold(&store);
    let change = delta(&snapshot);
    let row = Arc::clone(&change.rows[0].1);
    lazy.update(change);
    for _ in 0..3 {
        lazy.update(delta(&snapshot));
    }
    assert!(lazy.snapshots.is_empty());
    assert_eq!(Arc::strong_count(&row), 1, "the change was kept");
    let p = json!({"session":snapshot.key,"message_ids":["m1","m2"]});
    assert_eq!(
        lazy.read("context.states", &p).unwrap_err().code,
        "store_unavailable"
    );
    // A chat that was moved here, but whose data the store holds already: no
    // message of the person would help.
    lazy.known.insert(snapshot.key.clone());
    let meta = json!({"session":snapshot.key,"section":"meta"});
    let refusal = lazy.read("session_data.read", &meta).unwrap_err();
    assert_eq!(
        (refusal.code.as_str(), refusal.detail),
        ("store_unavailable", None)
    );
    // Rows that can be read again lack the changes that were let go.
    store.save_app_snapshot(&snapshot).unwrap();
    assert!(lazy.read("context.states", &p).is_err());
    assert!(lazy.cache.anew.asked(&snapshot.key));
    let mut whole = delta(&snapshot);
    whole
        .rows
        .insert(0, ("m1".into(), Arc::clone(&snapshot.messages["m1"])));
    whole.reset_from = Some(snapshot.base);
    whole.summaries_changed = true;
    whole.whole = true;
    lazy.update(whole);
    let result = lazy.read("context.states", &p).unwrap();
    assert_eq!(result["messages"][0]["state"], "summarized");
    assert_eq!(result["messages"][1]["state"], "dropped");
    assert!(!lazy.cache.anew.asked(&snapshot.key));
}

/// A read can load the chat's saved rows between the worker taking the request
/// for a whole update and the update's arrival. The update replaces what was
/// loaded, and brings the summaries back whether or not they changed.
#[test]
fn app_read_lazy_a_whole_update_replaces_rows_loaded_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "reloaded");
    let mut lazy = cold(&store);
    lazy.ensure_loaded(&snapshot.key).unwrap();
    assert!(lazy.snapshots.contains_key(&snapshot.key));

    let mut whole = delta(&snapshot);
    whole
        .rows
        .insert(0, ("m1".into(), Arc::clone(&snapshot.messages["m1"])));
    whole.reset_from = Some(snapshot.base);
    whole.whole = true;
    assert!(!whole.summaries_changed);
    lazy.update(whole);

    let held = &lazy.snapshots[&snapshot.key];
    assert!(!held.messages.contains_key("m3"), "a saved row stayed");
    assert_eq!(held.compartments.len(), 1, "the summaries were lost");
    let summary = json!({"session":snapshot.key,"compartment_id":"1"});
    let read = lazy.read("context.compartment", &summary).unwrap();
    assert_eq!(read["compartment"]["first_at_ms"], 10);
    assert_eq!(read["compartment"]["last_at_ms"], 10);
}

/// The sample set `mc-app-read-waiting-v1`: a chat that was imported or moved
/// here and has had no message since.
#[test]
fn reads_of_a_chat_that_waits_for_its_next_message_are_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let mut waiting = cold(&store);
    let session = SessionRef::new("thalamus-harness", "opencode2", "s-imported");
    waiting.known.insert(session.clone());
    let mut samples = BTreeMap::new();
    for (name, method, params) in [
        (
            "meta-waits",
            "session_data.read",
            json!({"session": session, "section": "meta"}),
        ),
        (
            "token-breakdown-waits",
            "session_data.read",
            json!({"session": session, "section": "token_breakdown"}),
        ),
        (
            "cache-why-waits",
            "context.cache_why",
            json!({"session": session}),
        ),
    ] {
        let refusal = waiting.read(method, &params).unwrap_err();
        let sample = json!({
            "name": name,
            "request": {"method": method, "params": params},
            "response": {"error": super::tests::without_read_causes(json!(refusal))},
        });
        let text = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap());
        samples.insert(format!("{name}.json"), text.into_bytes());
    }
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    super::tests::check_samples(&testdata.join("mc-app-read-waiting-v1"), samples);
}

#[test]
fn app_read_lazy_oversized_checkpoint_reply_keeps_the_size_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let mut snapshot = saved(&store, "large");
    snapshot.meta = json!({"value":"large ".repeat(REPLY_BUDGET / 3)});
    store.save_app_snapshot(&snapshot).unwrap();
    let mut lazy = cold(&store);
    let mut eager = eager(&store);
    let params = json!({"session":snapshot.key,"section":"meta"});
    for replica in [&mut lazy, &mut eager] {
        let value = replica.read("session_data.read", &params).unwrap();
        assert_eq!(
            reply_bytes("session_data.read", value).unwrap_err().code,
            "reply_too_large"
        );
    }
}

#[tokio::test]
async fn app_read_lazy_hydration_does_not_emit_a_watch_change() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let snapshot = saved(&store, "watched");
    let app = AppRead::new(Some(store.path.clone()), Some(context_path(&store)));
    let mut watch = app
        .watch("reader".into(), json!({"sessions":[snapshot.key]}))
        .await
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    assert_eq!(stats(&app).await, (0, 0), "the watched session starts cold");
    app.read(
        "session_data.read",
        json!({"session":snapshot.key,"section":"meta"}),
    )
    .await
    .unwrap();
    assert_eq!(stats(&app).await, (1, 1), "the read hydrates the session");

    // Both operations run on the same reader thread. Closing it after the
    // update lets the watch drain every notice they produced, in order.
    app.update(delta(&snapshot));
    drop(app);
    // Hang guard for a test that took <340 ms on Linux (8.5 s at 25× for Windows Arm).
    let notices = tokio::time::timeout(Duration::from_secs(450), async {
        let mut notices = Vec::new();
        while let Some(notice) = watch.recv().await.unwrap() {
            notices.push(notice);
        }
        notices
    })
    .await
    .expect("dropping the app reader must close the watch after the queued update");
    assert_eq!(
        notices.len(),
        1,
        "only the update emits a notice: {notices:?}"
    );
    assert_eq!(notices[0]["kind"], "changes");
    assert_eq!(notices[0]["sessions"], json!([snapshot.key]));
}

#[test]
#[ignore = "synthetic startup RSS and cold-read measurement; run in separate processes"]
fn app_read_lazy_synthetic_startup_footprint() {
    fn rss_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }
    let mode = std::env::var("APP_READ_STARTUP_MODE").expect("eager or lazy");
    assert!(matches!(mode.as_str(), "eager" | "lazy"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.db");
    let store = crate::store::Store::open(&path).unwrap();
    let mut conn = Connection::open(&path).unwrap();
    let tx = conn.transaction().unwrap();
    let snapshot = super::tests::fixture();
    let header = Header {
        base: 1,
        newest: 200,
        ready: true,
        meta: snapshot.meta,
        breakdown: snapshot.breakdown,
        window: snapshot.window,
    }
    .json();
    let mut headers = tx
        .prepare("INSERT INTO app_read_headers VALUES('runner','harness',?1,?2)")
        .unwrap();
    let mut messages = tx
        .prepare("INSERT INTO app_read_messages VALUES('runner','harness',?1,?2,?3,?4,?5)")
        .unwrap();
    let mut count = 0;
    for n in 0..3000 {
        let session = format!("s{n:04}");
        headers.execute(params![session, header]).unwrap();
        let len = if n == 0 {
            2000
        } else if n <= 2981 {
            200
        } else {
            100
        };
        for ordinal in 1..=len {
            let mid = format!("m{ordinal}");
            let row = json!({"message_id":mid,"state":"raw","compartment_id":null,"outside_reason":null,
                "split":null,"stamped_parts":["p1","p2"],"dropped_parts":[],
                "parts":{"tagged":2,"stamped":2,"dropped":0}});
            let row = row::Row::from_json(&mid, row).encode();
            messages
                .execute(params![session, mid, ordinal, ordinal * 10, row])
                .unwrap();
            count += 1;
        }
    }
    assert_eq!(count, 600_000);
    drop((headers, messages));
    tx.commit().unwrap();
    let row_bytes: u64 = conn
        .query_row(
            "SELECT SUM(length(row)) FROM app_read_messages",
            [],
            |row| crate::store::read_unsigned(row, 0),
        )
        .unwrap();
    drop(conn);
    let before = rss_kib();
    let started = Instant::now();
    let mut replica = if mode == "eager" {
        eager(&store)
    } else {
        cold(&store)
    };
    let startup_ms = started.elapsed().as_millis();
    let after = rss_kib();
    assert_eq!(
        replica.snapshots.len(),
        if mode == "eager" { 3000 } else { 0 }
    );
    let key = SessionRef::new("runner", "harness", "s0000");
    let start = Instant::now();
    replica
        .read(
            "session_data.read",
            &json!({"session":key,"section":"meta"}),
        )
        .unwrap();
    let first_read_us = start.elapsed().as_micros();
    let after_read = rss_kib();
    replica.activate(&key);
    assert_eq!(replica.snapshots[&key].messages.len(), 2000);
    println!("synthetic mode={mode} sessions=3000 messages={count} row_bytes={row_bytes} rss_before_kib={before} rss_startup_kib={after} rss_delta_kib={} startup_ms={startup_ms} first_read_2000_us={first_read_us} rss_after_read_kib={after_read}", after.saturating_sub(before));
}
