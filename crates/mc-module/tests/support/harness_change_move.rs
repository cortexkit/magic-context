use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};
use mc_module::move_in::{move_in, MoveRequest, Moved};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const FORWARD: &str = include_str!("../../testdata/harness-change-move/forward.json");
const PROJECT: &str = "git:synthetic-move";

#[tokio::test]
async fn translated_move_cleans_late_search_rows_from_an_unfenced_writer() {
    let dir = scratch("local-move-fence-window");
    let old_config = app_config("app-source", "mock");
    let old_key = old_config.session.clone();
    let target_config = app_config("app-target", "claude-code");
    let mut source = start_full(old_config, Settings::default(), Some(dir.clone())).await;
    source
        .play(&[
            user("Start the chat."),
            answer(),
            user("Continue the chat."),
            answer(),
        ])
        .await;
    assert_clean(&source);
    seed_app_rows(&dir);
    let serving = source.provider().module();
    let req = app_request(&old_key, &target_config, app_rows(4, true, true), 5);
    let conn = open_connection(&dir.join("mc.db"), Default::default()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_test_final_fence BEFORE INSERT ON schema_migrations_meta
        WHEN CASE WHEN json_valid(NEW.value) THEN json_extract(NEW.value,'$.state')='moved' END
        BEGIN SELECT RAISE(FAIL,'final fence temporarily unavailable'); END;",
    )
    .unwrap();
    let attempt = || {
        let db = ContextDb::open_for_move(&dir.join("mc.db")).unwrap();
        let store = Store::open_for_move(&dir.join("sessions.db")).unwrap();
        move_in(db, &store, &Settings::default().into(), &req)
    };
    assert!(attempt().unwrap_err().starts_with("move_incomplete:"));
    for session in [old_key.clone(), target_config.session.clone()] {
        let route = Route {
            session,
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        };
        let setup = SetupRequest::new(
            "head",
            target_config.model.clone(),
            target_config.context_window,
            target_config.output_reserve,
            target_config.rules.clone(),
            Vec::new(),
            1,
        );
        let result = serving.setup(route, setup);
        assert!(
            matches!(result,Err(mc_module::module::ModuleError::Gated(ref hold)) if hold.code=="session_moving"),
            "{result:?}"
        );
    }
    // A writer that ignores the hold can still leave rows after replay.
    conn.execute_batch(
        "DROP TRIGGER reject_test_final_fence;
        INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content)
        VALUES ('app-source','msg00004',4,'assistant','late index work');
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES ('app-source',4,last_insert_rowid(),1);",
    )
    .unwrap();
    let resumed = attempt().unwrap();
    assert!(!resumed.source_advanced);
    let remaining: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_fts WHERE session_id='app-source'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(
        serde_json::to_vec(&resumed).unwrap(),
        serde_json::to_vec(&attempt().unwrap()).unwrap()
    );
}

#[tokio::test]
async fn translated_move_stops_old_index_work_and_indexes_on_first_destination_setup() {
    let dir = scratch("local-move-search-hold");
    let mut source = indexed_move_source(&dir).await;
    let old = source.provider().route.session.clone();
    let target = app_config("app-target", "claude-code");
    let new = target.session.clone();
    let req = app_request(&old, &target, app_rows(4, true, true), 5);
    let mut conn = open_connection(&dir.join("mc.db"), Default::default()).unwrap();
    let original = indexed_row(&conn, &old.session, 4).unwrap().unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_test_batch BEFORE UPDATE OF start_message ON compartments
        BEGIN SELECT RAISE(FAIL,'pause after the move starts'); END;",
    )
    .unwrap();
    let first = move_in(
        ContextDb::open_for_move(&dir.join("mc.db")).unwrap(),
        &Store::open_for_move(&dir.join("sessions.db")).unwrap(),
        &Settings::default().into(),
        &req,
    );
    assert!(first.unwrap_err().starts_with("move_incomplete:"));
    conn.execute_batch("DROP TRIGGER reject_test_batch")
        .unwrap();
    mc_module::search::messages::index(&mut conn, &old.harness, &old.session, &[changed_tail()])
        .unwrap();
    assert_eq!(
        indexed_row(&conn, &old.session, 4).unwrap().as_ref(),
        Some(&original)
    );

    // The still-running source can send a notice before its foreground
    // worker has learned the hold. That notice must not advance search.
    *source.provider().client.notice_log.lock().unwrap() = Some(Vec::new());
    source
        .play(&[user("Do not index this message under the old name.")])
        .await;
    assert_clean(&source);
    assert_eq!(
        source
            .provider()
            .client
            .notice_log
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(source.host().entries().last().unwrap().ordinal, 5);
    assert_eq!(indexed_through(&conn, &old.session), 4);
    assert_eq!(
        indexed_row(&conn, &old.session, 4).unwrap().as_ref(),
        Some(&original)
    );
    assert!(indexed_row(&conn, &old.session, 5).unwrap().is_none());

    let moved = run(&dir, &req);
    assert!(!moved.source_advanced);
    assert_search_moved_without_dangling_pointers(&conn, &old, &new);
    assert_eq!(indexed_row(&conn, &new.session, 5).unwrap(), Some(original));
    assert_first_destination_setup_indexes_tail(source.provider(), target, moved).await;
    assert_search_moved_without_dangling_pointers(&conn, &old, &new);
}

#[tokio::test]
async fn translated_move_repairs_a_tail_replaced_before_activation_on_first_setup() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    let dir = scratch("local-move-preactivation-search-repair");
    let source = indexed_move_source(&dir).await;
    let old = source.provider().route.session.clone();
    let target = app_config("app-target", "claude-code");
    let new = target.session.clone();
    let req = app_request(&old, &target, app_rows(4, true, true), 5);
    let path = dir.join("mc.db");
    let conn = open_connection(&path, Default::default()).unwrap();
    let original = indexed_row(&conn, &old.session, 4).unwrap().unwrap().0;
    // Keep a higher rowid occupied so replacing the tail cannot reuse its id.
    conn.execute("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES ('other','other',1,'user','unrelated')", []).unwrap();

    let db = ContextDb::open_for_move(&path).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let old_key = old.clone();
    let new_session = new.session.clone();
    let mut attempted = false;
    db.with_connection(|conn| conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(move |event: TraceEvent<'_>| {
            // Staging has already planned the source by its fourth rowid.
            // After the first staging commit, another connection can write
            // before the activation commits the moving fences.
            if !attempted && matches!(event, TraceEvent::Profile(stmt, _) if stmt.sql().trim() == "COMMIT") {
                attempted = true;
                let _ = send.send(replace_tail_during_staging(&path, &old_key, &new_session));
            }
        }),
    )).unwrap();
    let result = move_in(
        db,
        &Store::open_for_move(&dir.join("sessions.db")).unwrap(),
        &Settings::default().into(),
        &req,
    );
    let replacement = receive
        .try_recv()
        .expect("observed the staging commit")
        .unwrap();
    assert_ne!(replacement.0, original);
    assert_eq!(replacement.1, "replacement words on the old runner");

    let moved = result.unwrap();
    assert!(moved.source_advanced, "the planned rowid no longer matches");
    assert_search_moved_without_dangling_pointers(&conn, &old, &new);
    assert!(indexed_row(&conn, &new.session, 5).unwrap().is_none());
    let source_rows: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_source WHERE session_id=?1 AND message_ordinal=5",
            [&new.session],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        source_rows, 0,
        "do not carry the digest of text that did not move"
    );
    assert_eq!(indexed_through(&conn, &new.session), 5);
    assert_first_destination_setup_indexes_tail(source.provider(), target, moved).await;
}

fn replace_tail_during_staging(
    path: &std::path::Path,
    old: &SessionRef,
    new_session: &str,
) -> Result<(i64, String), String> {
    let error = |e: rusqlite::Error| e.to_string();
    let mut conn = open_connection(path, Default::default()).map_err(error)?;
    let staged: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE CASE WHEN json_valid(value)
         THEN json_extract(value,'$.state')='staging' AND json_extract(value,'$.target.session')=?1 END)",
        [new_session], |row| row.get(0),
    ).map_err(error)?;
    let held: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key=?1)",
            [mc_module::move_in::fence_key(&old.harness, &old.session)],
            |row| row.get(0),
        )
        .map_err(error)?;
    if !staged || held {
        return Err(format!(
            "expected a staged plan without a source fence (staged={staged}, held={held})"
        ));
    }
    mc_module::search::messages::index(&mut conn, &old.harness, &old.session, &[changed_tail()])
        .map_err(error)?;
    indexed_row(&conn, &old.session, 4)
        .map_err(error)?
        .ok_or_else(|| "the indexed tail is missing".into())
}

fn changed_tail() -> Entry {
    Entry::new(
        4,
        "msg00004",
        Role::Assistant,
        7,
        vec![Part::new(
            "text",
            PartBody::Text {
                text: "replacement words on the old runner".into(),
            },
        )],
    )
}

fn indexed_row(
    conn: &Connection,
    session: &str,
    ordinal: i64,
) -> rusqlite::Result<Option<(i64, String)>> {
    conn.query_row(
        "SELECT f.rowid, f.content FROM message_fts_rowid_map m
             JOIN message_history_fts f ON f.rowid=m.fts_rowid AND f.session_id=m.session_id
             WHERE m.session_id=?1 AND m.message_ordinal=?2",
        rusqlite::params![session, ordinal],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

fn indexed_through(conn: &Connection, session: &str) -> i64 {
    conn.query_row(
        "SELECT last_indexed_ordinal FROM message_history_index WHERE session_id=?1",
        [session],
        |row| row.get(0),
    )
    .unwrap()
}

async fn indexed_move_source(dir: &std::path::Path) -> Runner<InProcess> {
    let old_config = app_config("app-source", "mock");
    let old = old_config.session.clone();
    let mut source = start_full(old_config, Settings::default(), Some(dir.to_owned())).await;
    source
        .play(&[
            user("Start the chat."),
            answer(),
            user("Continue the chat."),
            answer(),
        ])
        .await;
    assert_clean(&source);
    source.provider().module().idle(&old).await.unwrap();
    seed_app_rows(dir);
    source
}

fn assert_search_moved_without_dangling_pointers(
    conn: &Connection,
    old: &SessionRef,
    new: &SessionRef,
) {
    let count = |sql: &str, key: &str| {
        conn.query_row(sql, [key], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(
        count(
            "SELECT count(*) FROM message_history_fts WHERE session_id=?1",
            &old.session
        ),
        0
    );
    assert_eq!(count("SELECT count(*) FROM message_fts_rowid_map m LEFT JOIN message_history_fts f ON f.rowid=m.fts_rowid AND f.session_id=m.session_id WHERE m.session_id=?1 AND f.rowid IS NULL",&new.session),0);
}

async fn assert_first_destination_setup_indexes_tail(
    source: &InProcess,
    target: SessionConfig,
    moved: Moved,
) {
    let new = target.session.clone();
    let runner = start_destination(source, target, moved, 5).await;
    runner.provider().module().idle(&new).await.unwrap();
    let conn = Connection::open(source.stores.as_ref().unwrap().join("mc.db")).unwrap();
    assert_eq!(conn.query_row("SELECT count(*) FROM message_history_fts WHERE session_id=?1 AND message_id='msg00005' AND message_history_fts MATCH 'Imported'", [&new.session], |row| row.get::<_, i64>(0)).unwrap(), 1);
    let indexed = indexed_row(&conn, &new.session, 5).unwrap().unwrap();
    assert_eq!(indexed.1, "Imported app message 5.");
}

fn run(dir: &std::path::Path, request: &MoveRequest) -> Moved {
    let db = ContextDb::open_for_move(&dir.join("mc.db")).unwrap();
    let store = Store::open_for_move(&dir.join("sessions.db")).unwrap();
    move_in(db, &store, &Settings::default().into(), request).unwrap()
}

#[tokio::test]
async fn translated_move_setup_keeps_the_newest_and_accepts_the_added_results_endpoint() {
    let dir = scratch("translated-move-setup");
    ContextDb::create_for_tests(&dir.join("mc.db")).unwrap();
    Store::open(&dir.join("sessions.db")).unwrap();
    insert_summary(
        &dir,
        "oc-synthetic",
        1,
        (1, "oc-1"),
        (2, "oc-2"),
        "Summary of work and results",
    );
    insert_summary(
        &dir,
        "oc-synthetic",
        2,
        (3, "oc-3"),
        (6, "oc-6"),
        "Summary of later work",
    );
    let other = config("worker", Kind::OpenAi, free());
    let mut other = start_full(other, Settings::default(), Some(dir.clone())).await;
    other.play(&[user("Start the other chat."), answer()]).await;
    let mut move_config = config("head", Kind::OpenAi, free());
    let mut list: Value = serde_json::from_str(FORWARD).unwrap();
    list["source_harness"] = "mock".into();
    for row in list["messages"].as_array_mut().unwrap() {
        if let Some(ordinal) = row["entry"].as_u64() {
            row["mid"] = format!("msg{ordinal:05}").into();
        }
    }
    list["newest"]["mid"] = "msg00006".into();
    list["model"] = json!(move_config.model);
    list["rules"] = json!(move_config.rules);
    let request: MoveRequest = serde_json::from_value(list).unwrap();
    let moving = tokio::task::spawn_blocking({
        let dir = dir.clone();
        move || run(&dir, &request)
    });
    other
        .play(&[user("Continue the other chat."), answer()])
        .await;
    assert_clean(&other);
    let moved = moving.await.unwrap();
    let list: MoveRequest = serde_json::from_str(FORWARD).unwrap();
    move_config.session = list.session;
    move_config.tag_checkpoint = moved.tag_checkpoint;
    move_config.moved_in = Some(mc_mock_runner::runner::MovedIn {
        messages: (1..=6)
            .map(|i| {
                (
                    if i % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    format!("Translated message {i}."),
                )
            })
            .collect(),
        view: moved.view.clone(),
    });
    let mut target = start_full(move_config, Settings::default(), Some(dir.clone())).await;
    let before = format!("{:?}", target.host().rendered());
    assert!(
        before.contains("Translated message 6.") && !before.contains("Translated message 5."),
        "{before}"
    );
    assert!(before.contains("Summary of work and results"), "{before}");
    assert_eq!(target.host().applied_version(), Some(moved.view.version));
    target.play(&[answer()]).await;
    assert_clean(&target);
    let conn = Connection::open(dir.join("mc.db")).unwrap();
    let endpoints = conn.prepare("SELECT end_message,end_message_id FROM compartments WHERE session_id='cc-synthetic' ORDER BY sequence").unwrap()
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(endpoints, [(3, "msg00003".into()), (6, "msg00006".into())]);
    assert!(
        target.report.requests.len() == 1,
        "{:?}",
        target.report.requests
    );
}

fn app_config(session: &str, harness: &str) -> SessionConfig {
    let mut config = config("head", Kind::OpenAi, free());
    config.session = SessionRef::new("mock-runner", harness, session);
    config.project = Some(mc_mock_runner::runner::Project {
        id: PROJECT.into(),
        root: "/synthetic-move".into(),
    });
    config
}

fn app_request(
    from: &SessionRef,
    to: &SessionConfig,
    rows: Vec<Value>,
    newest: u64,
) -> MoveRequest {
    serde_json::from_value(json!({
        "session":to.session, "source_harness":from.harness, "source_session":from.session,
        "source_runner_entries":true, "messages":rows, "preset":to.preset,
        "rules":to.rules, "model":to.model, "context_window":to.context_window,
        "output_reserve":to.output_reserve, "now":to.start_ms,
        "newest": {"mid": format!("msg{newest:05}"), "ordinal":newest,"digest":"synthetic"},
    }))
    .unwrap()
}

fn app_rows(total: u64, translate: bool, split: bool) -> Vec<Value> {
    let mut rows = Vec::new();
    for from in 1..=total {
        let entry = if split && from > 1 { from + 1 } else { from };
        let mut row = json!({"entry":entry, "mid":format!("msg{entry:05}"), "source_entry":from});
        if translate {
            row["source_mid"] = format!("msg{from:05}").into();
        }
        rows.push(row);
        if split && from == 1 {
            rows.push(json!({"entry":2,"mid":"msg00002","source_entry":null,"added":true}));
        }
    }
    rows
}

async fn app_read(module: &Module<HostClient>, method: &str, params: Value) -> Value {
    match module.app_request(method, params).await {
        Ok(mut body) => {
            // This clock is sampled when the app reply is read. Keep the
            // field's shape without pinning the time the test happened to run.
            if let Some(at) = body.get_mut("as_of_ms") {
                *at = 0.into();
            }
            body
        }
        Err(refusal) => serde_json::to_value(refusal).unwrap(),
    }
}

async fn app_surfaces(
    module: &Module<HostClient>,
    from: &SessionRef,
    to: &SessionRef,
    total: u64,
) -> Value {
    let reads = |session: SessionRef| async move {
        json!({
            "context.states": app_read(module, "context.states", json!({"session": session,"message_ids":["msg00001",format!("msg{total:05}")]})).await,
            "context.head": app_read(module, "context.head", json!({"session": session})).await,
            "notes.page": app_read(module, "notes.page", json!({"project":PROJECT,"session":session})).await,
        })
    };
    json!({
        "source": reads(from.clone()).await,
        "destination": reads(to.clone()).await,
        "sessions.page": app_read(module, "sessions.page", json!({"project":PROJECT})).await,
        "memories.get": app_read(module, "memories.get", json!({"id":1})).await,
    })
}

fn seed_app_rows(dir: &std::path::Path) {
    let conn = open_connection(&dir.join("mc.db"), Default::default()).unwrap();
    insert_summary(
        dir,
        "app-source",
        1,
        (1, "msg00001"),
        (3, "msg00003"),
        "App sample history",
    );
    conn.execute_batch(
        "INSERT INTO notes(session_id,harness,project_path,type,content,created_at,updated_at) VALUES ('app-source','mock','git:synthetic-move','session','Sample note',1,1);
         INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,source_session_id,first_seen_at,created_at,updated_at,last_seen_at,status)
           VALUES (1,'project','git:synthetic-move','swe:project-rules','PROJECT_RULES','Sample memory','sample','app-source',1,1,1,1,'active');
         INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key,after_text)
           VALUES (1,1,'Old sample memory',1,'revised','[]','[\"app-source\"]','app-sample-history','Sample memory');",
    ).unwrap();
}

fn persist_app_project(dir: &std::path::Path, session: &SessionRef) {
    // The test runner doesn't serve Entorhinal's memory-context lookup.
    // Record the project attachment the app reader reloads on startup.
    Connection::open(dir.join("sessions.db")).unwrap().execute(
        "INSERT OR REPLACE INTO memory_contexts(runner,harness,session,context) VALUES (?1,?2,?3,?4)",
        rusqlite::params![session.runner, session.harness, session.session, json!({"project_id":PROJECT}).to_string()],
    ).unwrap();
}

/// Writes a sample only when its bytes change, so a run that leaves a tagged
/// sample folder as it is never rewrites it.
fn write_if_changed(path: &std::path::Path, body: &str) {
    if std::fs::read_to_string(path).ok().as_deref() != Some(body) {
        std::fs::write(path, body).unwrap();
    }
}

fn remember_sample(mut value: Value, path: &str) {
    // The watch cursor names this process's hub, not the session or move.
    for phase in ["forward", "reverse"] {
        for event in ["watch_at_subscribe", "watch_after_destination_setup"] {
            if value[phase][event]["cursor"].is_string() {
                value[phase][event]["cursor"] = "<watch cursor>".into();
            }
        }
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(path);
    let body = format!("{}\n", serde_json::to_string_pretty(&value).unwrap());
    if std::env::var_os("MC_WRITE_MOVE_APP_SAMPLES").is_some() {
        write_if_changed(&path, &body);
    } else {
        assert_eq!(body, std::fs::read_to_string(path).unwrap());
    }
}

const LOCAL_MOVE_V2: &str = "mc-app-read-local-move-samples-v2";

fn remember_local_move_samples(samples: [(&str, Value); 3]) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(LOCAL_MOVE_V2);
    let mut names: Vec<_> = samples.iter().map(|(name, _)| *name).collect();
    for (name, value) in samples {
        remember_sample(value, &format!("{LOCAL_MOVE_V2}/{name}"));
    }
    names.push("README.md");
    names.sort_unstable();
    let sums: String = names
        .into_iter()
        .map(|name| {
            format!(
                "{:x}  {name}\n",
                Sha256::digest(std::fs::read(root.join(name)).unwrap())
            )
        })
        .collect();
    let path = root.join("SHA256SUMS");
    if std::env::var_os("MC_WRITE_MOVE_APP_SAMPLES").is_some() {
        write_if_changed(&path, &sums);
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), sums);
}

#[test]
fn published_local_move_v1_sample_files_are_unchanged() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/mc-app-read-local-move-samples-v1");
    for (name, sha) in [
        (
            "README.md",
            "4ef362feced58a8320d5024769fed1d7185cff597ef1f8c873a8d61fcdb913d2",
        ),
        (
            "SHA256SUMS",
            "c8c16913cfb225ca1d3b6b4fa27caa482acaaec3b7c4d6bfab80a157273034c4",
        ),
        (
            "context-states-session-moved.json",
            "c4184b8b468ac24d0d5c435d5d0e1282edc7a9dd0e9ca20aa0bf2c1bcdc984e5",
        ),
    ] {
        let bytes = std::fs::read(root.join(name)).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes)),
            sha,
            "changed v1 file {name}"
        );
    }
}

async fn start_destination(
    source: &InProcess,
    mut config: SessionConfig,
    moved: Moved,
    total: u64,
) -> Runner<InProcess> {
    config.moved_in = Some(mc_mock_runner::runner::MovedIn {
        messages: (1..=total)
            .map(|i| {
                (
                    if i % 2 == 0 {
                        Role::Assistant
                    } else {
                        Role::User
                    },
                    format!("Imported app message {i}."),
                )
            })
            .collect(),
        view: moved.view,
    });
    config.tag_checkpoint = moved.tag_checkpoint;
    // Both names use the same live module. Starting a new module here would
    // see the startup hold but could not notify the source's watchers.
    let mut route = source.route.clone();
    route.session = config.session.clone();
    let provider = InProcess {
        route,
        module: Mutex::new(source.module()),
        client: source.client.clone(),
        settings: source.settings.clone(),
        stores: source.stores.clone(),
        pre_user: false,
        restart_after_keep: Mutex::new(false),
        reader_exits: Mutex::new(None),
    };
    let runner = Runner::start(config, provider).await.unwrap();
    *runner.provider().client.host.lock().unwrap() = Some(runner.host().clone());
    runner.provider().module().flush_app_snapshots().await;
    runner
}

async fn app_read_fence(module: &Module<HostClient>) {
    // This requests a reply from the same app reader that handles the queued
    // move invalidation. The invalidation has sent all its watch frames
    // before the reader can answer this request.
    tokio::time::timeout(
        EXCHANGE_WATCHDOG,
        module
            .app_read()
            .read("sessions.page", json!({"project":PROJECT})),
    )
    .await
    .expect("the app reader did not handle the fence")
    .unwrap();
}

async fn queued_watch_events(watch: &mut mc_module::app_read::Subscription) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        // A cooperative yield is not evidence that the queue is empty.
        let next = tokio::task::unconstrained(watch.recv());
        tokio::pin!(next);
        match poll_once(next.as_mut()).await {
            std::task::Poll::Ready(result) => events.push(result.unwrap().expect("watch closed")),
            std::task::Poll::Pending => return events,
        }
    }
}

async fn one_move_notification(
    watch: &mut mc_module::app_read::Subscription,
    from: &SessionRef,
) -> Value {
    let events = queued_watch_events(watch).await;
    assert_eq!(
        events.len(),
        1,
        "destination Setup must send one source event: {events:?}"
    );
    let event = events.into_iter().next().unwrap();
    assert_eq!(event["kind"], "changes");
    assert_eq!(event["sessions"], json!([from]));
    event
}

#[tokio::test]
async fn harness_change_move_app_reads_and_watches_record_the_moved_source() {
    for translated in [false, true] {
        let dir = scratch(if translated {
            "apps-translated-move"
        } else {
            "apps-same-id-move"
        });
        let source_key = app_config("app-source", "mock").session;
        let mut source = start_full(
            app_config("app-source", "mock"),
            Settings::default(),
            Some(dir.clone()),
        )
        .await;
        source
            .play(&[
                user("Start the chat."),
                answer(),
                user("Continue the chat."),
                answer(),
            ])
            .await;
        assert_clean(&source);
        let serving = source.provider().module();
        serving.flush_app_snapshots().await;
        seed_app_rows(&dir);
        persist_app_project(&dir, &source_key);
        let target_config = app_config("app-target", "claude-code");
        let target_key = target_config.session.clone();
        let total = if translated { 5 } else { 4 };
        let mut watch = serving
            .app_watch("synthetic-app".into(), json!({"sessions":[source_key]}))
            .await
            .unwrap();
        let subscribed = watch.recv().await.unwrap().unwrap();
        let mut alias = source_key.clone();
        alias.runner = "unseen-runner".into();
        let mut multi_watch = serving
            .app_watch(
                "multi-session-app".into(),
                json!({"sessions":[source_key,alias,target_key]}),
            )
            .await
            .unwrap();
        multi_watch.recv().await.unwrap().unwrap();
        let request = app_request(
            &source_key,
            &target_config,
            app_rows(4, translated, translated),
            total,
        );
        let moved = run(&dir, &request);
        let offline = app_surfaces(&serving, &source_key, &target_key, total).await;
        app_read_fence(&serving).await;
        assert!(
            queued_watch_events(&mut watch).await.is_empty(),
            "offline move unexpectedly sent a watch event"
        );
        let target = start_destination(source.provider(), target_config, moved, total).await;
        app_read_fence(&serving).await;
        let forward_event = one_move_notification(&mut watch, &source_key).await;
        let multi_events = queued_watch_events(&mut multi_watch).await;
        let (multi_event, later) = multi_events
            .split_first()
            .expect("the multi-watch missed the move");
        assert_eq!(multi_event["kind"], "changes");
        assert_eq!(multi_event["sessions"], json!([source_key, alias]));
        // The next event may be for the destination's new projection, but
        // neither alias of the old chat can be sent again.
        for event in later {
            assert_eq!(event["sessions"], json!([target_key]));
        }
        let serving_target = target.provider().module();
        persist_app_project(&dir, &target_key);
        let after_setup = app_surfaces(&serving_target, &source_key, &target_key, total).await;
        for op in ["context.states", "context.head", "notes.page"] {
            let refusal = &after_setup["source"][op];
            assert_eq!(refusal["code"], "session_moved");
            assert_eq!(refusal["detail"]["moved_to"], json!(target_key));
            assert_eq!(refusal["detail"]["session"], json!(source_key), "{op}");
        }
        assert_eq!(
            after_setup["sessions.page"]["sessions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            after_setup["sessions.page"]["sessions"][0]["session"],
            json!(target_key)
        );
        let watch_refusal = match serving_target
            .app_watch("late-app".into(), json!({"sessions":[source_key]}))
            .await
        {
            Ok(_) => panic!("a new watch was accepted for the moved chat"),
            Err(error) => serde_json::to_value(error).unwrap(),
        };
        assert_eq!(watch_refusal, after_setup["source"]["context.states"]);
        if translated {
            let watch_params = json!({"sessions":[target_key, alias]});
            let multi_refusal = serving_target
                .app_watch("late-multi-app".into(), watch_params.clone())
                .await
                .err()
                .expect("a new watch was accepted with a moved second chat");
            assert_eq!(multi_refusal.code, "session_moved");
            assert_eq!(
                multi_refusal.detail,
                Some(json!({"moved_to":target_key, "session":alias}))
            );

            let read_params = json!({"session":source_key, "section":"meta"});
            let session_data_refusal =
                app_read(&serving_target, "session_data.read", read_params.clone()).await;
            assert_eq!(session_data_refusal, watch_refusal);
            remember_local_move_samples([
                (
                    "context-states-session-moved.json",
                    after_setup["source"]["context.states"].clone(),
                ),
                (
                    "context-watch-second-session-moved.json",
                    json!({
                        "request":{"method":"context.watch", "params":watch_params},
                        "refusal":multi_refusal,
                    }),
                ),
                (
                    "session-data-read-session-moved.json",
                    json!({
                        "request":{"method":"session_data.read", "params":read_params},
                        "refusal":session_data_refusal,
                    }),
                ),
            ]);
        }
        let mut reverse_watch = serving_target
            .app_watch("synthetic-app".into(), json!({"sessions":[target_key]}))
            .await
            .unwrap();
        let reverse_subscribed = reverse_watch.recv().await.unwrap().unwrap();
        let fresh = app_config("app-return", "opencode2");
        let req = app_request(
            &target_key,
            &fresh,
            app_rows(total, translated, false),
            total,
        );
        let moved = run(&dir, &req);
        let reversed = app_surfaces(&serving_target, &target_key, &fresh.session, total).await;
        app_read_fence(&serving_target).await;
        assert!(
            queued_watch_events(&mut reverse_watch).await.is_empty(),
            "offline reverse move unexpectedly sent a watch event"
        );
        let reopened =
            InProcess::new_module(HostClient::default(), Settings::default(), Some(&dir));
        let restarted = app_surfaces(&reopened, &target_key, &fresh.session, total).await;
        let fresh_key = fresh.session.clone();
        let returning = start_destination(target.provider(), fresh, moved, total).await;
        app_read_fence(&serving_target).await;
        let reverse_event = one_move_notification(&mut reverse_watch, &target_key).await;
        persist_app_project(&dir, &fresh_key);
        let returning_module = returning.provider().module();
        let reverse_after_setup =
            app_surfaces(&returning_module, &target_key, &fresh_key, total).await;
        let earlier = app_read(
            &returning_module,
            "context.states",
            json!({"session":source_key,"message_ids":["msg00001"]}),
        )
        .await;
        assert_eq!(earlier["detail"]["moved_to"], json!(fresh_key));
        assert_eq!(
            reverse_after_setup["source"]["context.states"]["detail"]["moved_to"],
            json!(fresh_key)
        );
        assert_eq!(
            reverse_after_setup["sessions.page"]["sessions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        remember_sample(
            json!({
                "forward": {"watch_at_subscribe":subscribed,"watch_after_move":null,"offline":offline,"after_destination_setup":after_setup,"watch_after_destination_setup":forward_event,"late_watch_refusal":after_setup["source"]["context.states"]},
                "reverse": {"watch_at_subscribe":reverse_subscribed,"watch_after_move":null,"offline":reversed,"after_restart":restarted,"after_destination_setup":reverse_after_setup,"watch_after_destination_setup":reverse_event,"earliest_name_after_setup":earlier},
            }),
            if translated {
                "harness-change-move/apps-translated-id-local-holds.json"
            } else {
                "harness-change-move/apps-same-id-local-holds.json"
            },
        );
    }
}

#[tokio::test]
async fn same_harness_and_session_runner_move_keeps_app_bytes() {
    let dir = scratch("apps-runner-only-move");
    let mut source = start_full(
        app_config("app-source", "mock"),
        Settings::default(),
        Some(dir.clone()),
    )
    .await;
    source
        .play(&[
            user("Start the chat."),
            answer(),
            user("Continue the chat."),
            answer(),
        ])
        .await;
    assert_clean(&source);
    let from = source.provider().route.session.clone();
    let serving = source.provider().module();
    serving.flush_app_snapshots().await;
    seed_app_rows(&dir);
    persist_app_project(&dir, &from);
    open_connection(&dir.join("mc.db"), Default::default()).unwrap().execute(
        "UPDATE compartments SET end_message=4,end_message_id='msg00004' WHERE session_id='app-source'",
        [],
    ).unwrap();

    let mut target = app_config("app-source", "mock");
    target.session.runner = "other-mock-runner".into();
    let to = target.session.clone();
    let request = serde_json::from_value(json!({
        "session":to, "source_harness":from.harness, "source_session":from.session,
        "preset":target.preset,"rules":target.rules,"model":target.model,
        "context_window":target.context_window,"output_reserve":target.output_reserve,"now":target.start_ms,
        "newest":{"mid":"msg00004","ordinal":4,"digest":"synthetic"},"before_newest":"msg00003",
    })).unwrap();
    let before = app_surfaces(&serving, &from, &to, 4).await;
    let moved = run(&dir, &request);
    let offline = app_surfaces(&serving, &from, &to, 4).await;
    target.tag_checkpoint = moved.tag_checkpoint;
    target.moved_in = Some(mc_mock_runner::runner::MovedIn {
        messages: (1..=4)
            .map(|i| {
                (
                    if i % 2 == 0 {
                        Role::Assistant
                    } else {
                        Role::User
                    },
                    format!("Imported app message {i}."),
                )
            })
            .collect(),
        view: moved.view,
    });
    let target = start_full(target, Settings::default(), Some(dir.clone())).await;
    target.provider().module().flush_app_snapshots().await;
    persist_app_project(&dir, &to);
    let after_setup = app_surfaces(&target.provider().module(), &from, &to, 4).await;
    let reopened = InProcess::new_module(HostClient::default(), Settings::default(), Some(&dir));
    let restarted = app_surfaces(&reopened, &from, &to, 4).await;
    let body = format!("{}\n", serde_json::to_string_pretty(&json!({
        "before":before,"offline":offline,"after_destination_setup":after_setup,"after_restart":restarted,
    })).unwrap());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/harness-change-move/apps-runner-only.json");
    if std::env::var_os("MC_WRITE_MOVE_APP_SAMPLES").is_some() {
        write_if_changed(&path, &body);
    } else {
        assert_eq!(body.as_bytes(), std::fs::read(path).unwrap());
    }
}
