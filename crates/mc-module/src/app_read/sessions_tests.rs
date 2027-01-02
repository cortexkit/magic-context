use super::fixture_tests::{head, worker, Fixture, EMPTY, PROJECT, T};
use super::*;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use std::cell::RefCell;

thread_local! {
    static NOTE_READS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn note_read(event: TraceEvent<'_>) {
    if let TraceEvent::Stmt(_, sql) = event {
        if sql.contains("FROM notes") {
            NOTE_READS.with(|reads| reads.borrow_mut().push(sql.to_owned()));
        }
    }
}

/// Each statement reading the notes table that `work` runs on the
/// replica's `context.db` connection.
fn note_reads<R>(replica: &mut Replica, work: impl FnOnce(&mut Replica) -> R) -> (R, Vec<String>) {
    NOTE_READS.with(|reads| reads.borrow_mut().clear());
    let conn = replica.context.as_mut().unwrap();
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(note_read))
        .unwrap();
    let result = work(replica);
    let conn = replica.context.as_mut().unwrap();
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    (result, NOTE_READS.with(RefCell::take))
}

/// A note of `harness`/`session` in `project`, written beside the fixture's
/// own notes 1 to 4.
fn note(
    conn: &Connection,
    id: i64,
    kind: &str,
    status: &str,
    session: (&str, &str),
    project: &str,
) {
    conn.execute(
        "INSERT INTO notes (id, type, status, content, harness, session_id, project_path, created_at, updated_at)
           VALUES (?1, ?2, ?3, 'A note.', ?4, ?5, ?6, ?7, ?7)",
        params![id, kind, status, session.0, session.1, project, T + id],
    )
    .unwrap();
}

fn counts(page: &Value) -> Vec<(String, i64)> {
    page["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["session"]["session"].as_str().unwrap().to_owned(),
                row["note_count"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn sessions(page: &Value) -> Vec<String> {
    page["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["session"]["session"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn sessions_page_lists_the_projects_compacted_sessions_newest_activity_first() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let page = replica
        .read("sessions.page", &json!({"project":PROJECT}))
        .unwrap();
    assert_eq!(sessions(&page), ["s", "s-worker", "s-reader"]);
    assert_eq!(
        page["sessions"][0],
        json!({"session": head(), "preset": "head", "last_activity_at": T + 9_000_000, "note_count": 1})
    );
    assert_eq!(page["sessions"][2]["preset"], "reader");
    let mut params = json!({"project":PROJECT,"limit":2});
    let first = replica.read("sessions.page", &params).unwrap();
    assert_eq!(sessions(&first), ["s", "s-worker"]);
    params["cursor"] = first["next"].clone();
    let second = replica.read("sessions.page", &params).unwrap();
    assert_eq!(sessions(&second), ["s-reader"]);
    assert!(second.get("next").is_none());
    let workers = replica
        .read(
            "sessions.page",
            &json!({"project":PROJECT,"preset":"worker"}),
        )
        .unwrap();
    assert_eq!(sessions(&workers), ["s-worker"]);
    let pi = replica
        .read("sessions.page", &json!({"project":PROJECT,"harness":"pi"}))
        .unwrap();
    assert_eq!(sessions(&pi), ["s-reader"]);
    // A session with no message yet has no last activity.
    let empty = replica
        .read("sessions.page", &json!({"project":EMPTY}))
        .unwrap();
    assert_eq!(
        empty["sessions"],
        json!([{"session":{"runner":"thalamus-harness","harness":"opencode2","session":"s-empty"},"preset":"head","note_count":0}])
    );
    for (params, code) in [
        (json!({"project":"pj-never"}), "project_unknown"),
        (
            json!({"project":PROJECT,"preset":"dreamer"}),
            "invalid_params",
        ),
        (json!({"project":PROJECT,"limit":51}), "invalid_params"),
    ] {
        assert_eq!(
            replica.read("sessions.page", &params).unwrap_err().code,
            code
        );
    }
}

#[test]
fn each_session_row_counts_the_live_notes_notes_page_lists_for_it() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    // The fixture gives session `s` (opencode2) one active and one
    // dismissed note, and the project two smart notes.
    note(&conn, 10, "session", "active", ("opencode2", "s"), PROJECT);
    note(&conn, 11, "session", "active", ("pi", "s-reader"), PROJECT);
    note(
        &conn,
        12,
        "session",
        "dismissed",
        ("opencode2", "s-worker"),
        PROJECT,
    );
    // Not `s`'s notes in this project: another project's, another
    // harness's session with the same id, and a smart note naming it.
    note(
        &conn,
        13,
        "session",
        "active",
        ("opencode2", "s"),
        "pj-other",
    );
    note(&conn, 14, "session", "active", ("pi", "s"), PROJECT);
    note(&conn, 15, "smart", "pending", ("opencode2", "s"), PROJECT);
    let mut replica = fixture.replica();
    let page = replica
        .read("sessions.page", &json!({"project":PROJECT}))
        .unwrap();
    assert_eq!(
        counts(&page),
        [
            ("s".to_owned(), 2),
            ("s-worker".to_owned(), 0),
            ("s-reader".to_owned(), 1)
        ]
    );
    // Each count is what notes.page lists for that session as live.
    for row in page["sessions"].as_array().unwrap() {
        let notes = replica
            .read(
                "notes.page",
                &json!({"project":PROJECT,"session":row["session"],"type":"session"}),
            )
            .unwrap();
        let live = notes["notes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|note| note["status"] != "dismissed")
            .count();
        assert_eq!(row["note_count"], live, "{row}");
    }
    // A session with no note at all counts zero.
    let empty = replica
        .read("sessions.page", &json!({"project":EMPTY}))
        .unwrap();
    assert_eq!(counts(&empty), [("s-empty".to_owned(), 0)]);
}

#[test]
fn a_page_reads_its_note_counts_in_one_query() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    note(
        &conn,
        10,
        "session",
        "active",
        ("opencode2", "s-worker"),
        PROJECT,
    );
    note(
        &conn,
        11,
        "session",
        "active",
        ("opencode2", "s-worker"),
        PROJECT,
    );
    let mut replica = fixture.replica();
    let params = json!({"project":PROJECT,"limit":2});
    let (page, reads) = note_reads(&mut replica, |replica| {
        replica.read("sessions.page", &params).unwrap()
    });
    assert_eq!(
        counts(&page),
        [("s".to_owned(), 1), ("s-worker".to_owned(), 2)]
    );
    assert_eq!(reads.len(), 1, "{reads:?}");
    // The query names exactly the page's sessions: the reader on the next
    // page is not read.
    assert_eq!(reads[0].matches('?').count(), 1 + 2, "{}", reads[0]);
    let mut next = params.clone();
    next["cursor"] = page["next"].clone();
    let (second, reads) = note_reads(&mut replica, |replica| {
        replica.read("sessions.page", &next).unwrap()
    });
    assert_eq!(counts(&second), [("s-reader".to_owned(), 0)]);
    assert_eq!(reads.len(), 1, "{reads:?}");
    // A page with no row reads no note.
    let (none, reads) = note_reads(&mut replica, |replica| {
        replica
            .read("sessions.page", &json!({"project":EMPTY,"preset":"reader"}))
            .unwrap()
    });
    assert_eq!(none["sessions"], json!([]));
    assert!(reads.is_empty(), "{reads:?}");
}

/// The note counts of a page are found through the session index, for the
/// page's sessions only, however many notes the project holds. Prints what
/// the read costs on a store of a few thousand notes (run with
/// `--nocapture` to see it).
#[test]
fn note_counts_use_the_session_index_on_a_store_of_thousands_of_notes() {
    const MANY: &str = "pj-many";
    let fixture = Fixture::new();
    let mut conn = fixture.context();
    let keys: Vec<SessionRef> = (0..150)
        .map(|index| SessionRef::new("thalamus-harness", "opencode2", format!("m-{index:03}")))
        .collect();
    let tx = conn.transaction().unwrap();
    let mut id = 100;
    for key in &keys {
        // Twenty notes per session, every third dismissed.
        for index in 0..20 {
            id += 1;
            let status = if index % 3 == 0 {
                "dismissed"
            } else {
                "active"
            };
            note(
                &tx,
                id,
                "session",
                status,
                ("opencode2", &key.session),
                MANY,
            );
        }
    }
    for index in 0..2000 {
        id += 1;
        let session = format!("other-{}", index % 100);
        note(
            &tx,
            id,
            "session",
            "active",
            ("opencode2", &session),
            "pj-other",
        );
    }
    tx.commit().unwrap();
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM notes", [], |row| row.get(0))
        .unwrap();
    let mut replica = fixture.replica();
    for key in &keys {
        replica.session_seen(key.clone(), MANY.into(), "/work/many".into(), "head".into());
    }

    // A full page: fifty rows, the most sessions.page sends.
    let started = std::time::Instant::now();
    let (page, reads) = note_reads(&mut replica, |replica| {
        replica
            .read("sessions.page", &json!({"project":MANY}))
            .unwrap()
    });
    let page_elapsed = started.elapsed();
    let rows = counts(&page);
    assert_eq!(rows.len(), 50);
    assert!(rows.iter().all(|(_, count)| *count == 13), "{rows:?}");
    assert_eq!(reads.len(), 1, "{reads:?}");

    // The same query for a hundred sessions, run directly.
    let hundred: Vec<&SessionRef> = keys.iter().take(100).collect();
    let started = std::time::Instant::now();
    let (counted, reads) = note_reads(&mut replica, |replica| {
        replica.note_counts(MANY, &hundred).unwrap()
    });
    let hundred_elapsed = started.elapsed();
    assert_eq!(counted.len(), 100);
    assert!(counted.values().all(|count| *count == 13));
    let sql = &reads[0];
    let conn = replica.context.as_ref().unwrap();
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(
            rusqlite::params_from_iter(vec![rusqlite::types::Value::Null; 1 + 100]),
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|step| step.contains("USING INDEX idx_notes_session_status (session_id=?)")),
        "{plan:?}"
    );
    assert!(
        !plan.iter().any(|step| step.starts_with("SCAN notes")
            || step.contains("idx_notes_project_status")
            || step.contains("idx_notes_type_status")),
        "{plan:?}"
    );
    // What the statement does: virtual machine steps, rows read by a full
    // scan, and the time of the whole read.
    let mut statement = conn.prepare(sql).unwrap();
    let mut binds = vec![rusqlite::types::Value::Text(MANY.into())];
    binds.extend(
        hundred
            .iter()
            .map(|key| rusqlite::types::Value::Text(key.session.clone())),
    );
    let groups = statement
        .query_map(rusqlite::params_from_iter(binds), |_| Ok(()))
        .unwrap()
        .count();
    assert_eq!(groups, 100);
    let steps = statement.get_status(rusqlite::StatementStatus::VmStep);
    let scanned = statement.get_status(rusqlite::StatementStatus::FullscanStep);
    assert_eq!(scanned, 0);
    eprintln!(
        "note counts: {total} notes in the store; page of 50 read in {page_elapsed:?}; \
         100 sessions counted in {hundred_elapsed:?}, {steps} VM steps, {scanned} full-scan steps; \
         plan {plan:?}"
    );
}

#[test]
fn a_session_set_up_in_this_process_joins_its_project_and_names_its_folder() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let moved = worker();
    replica.session_seen(
        moved.clone(),
        EMPTY.into(),
        "/work/empty".into(),
        "worker".into(),
    );
    let page = replica
        .read("sessions.page", &json!({"project":EMPTY}))
        .unwrap();
    assert_eq!(sessions(&page), ["s-worker", "s-empty"]);
    // A session belongs to one project.
    let old = replica
        .read("sessions.page", &json!({"project":PROJECT}))
        .unwrap();
    assert_eq!(sessions(&old), ["s", "s-reader"]);
    replica.session_seen(head(), "pj-new".into(), "/work/new".into(), "head".into());
    assert!(replica
        .read(
            "memories.page",
            &json!({"level":"project","owner":"pj-new"})
        )
        .is_ok());
}

#[test]
fn notes_page_shows_the_projects_notes_most_recently_updated_first() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let page = replica
        .read("notes.page", &json!({"project":PROJECT}))
        .unwrap();
    let ids: Vec<i64> = page["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [4, 3, 2, 1]);
    assert_eq!(
        page["notes"][0],
        json!({"id":4,"type":"smart","status":"ready","content":"Bump the pinned host.","created_at":1_700_000_300_000_i64,"updated_at":1_700_000_400_000_i64,"condition":"a new host release is out","ready_reason":"host 1.4.2 was released"})
    );
    // A session note names its session, with the runner when only one is
    // known for it.
    assert_eq!(page["notes"][3]["session"], json!(head()));
    let first = replica
        .read("notes.page", &json!({"project":PROJECT,"limit":3}))
        .unwrap();
    let second = replica
        .read(
            "notes.page",
            &json!({"project":PROJECT,"limit":3,"cursor":first["next"]}),
        )
        .unwrap();
    assert_eq!(second["notes"][0]["id"], 1);
    assert!(second.get("next").is_none());
    let smart = replica
        .read(
            "notes.page",
            &json!({"project":PROJECT,"type":"smart","status":"pending"}),
        )
        .unwrap();
    assert_eq!(smart["notes"].as_array().unwrap().len(), 1);
    let session = replica
        .read("notes.page", &json!({"project":PROJECT,"session":head()}))
        .unwrap();
    assert_eq!(session["notes"].as_array().unwrap().len(), 2);
    assert_eq!(
        replica
            .read("notes.page", &json!({"project":EMPTY}))
            .unwrap()["notes"],
        json!([])
    );
    // An import brings a project's notes before a chat of it is set up here.
    fixture
        .context()
        .execute(
            "INSERT INTO notes(type, status, content, session_id, harness, project_path,
               created_at, updated_at)
             VALUES ('session', 'active', 'From the old store.', 's-old', 'opencode2',
               'pj-imported', 5, 5)",
            [],
        )
        .unwrap();
    let imported = replica
        .read("notes.page", &json!({"project":"pj-imported"}))
        .unwrap();
    assert_eq!(imported["notes"][0]["content"], "From the old store.");
    // Alfonso shows an unknown project as one without notes, so a store that
    // can't be read has to say so.
    let mut failing = fixture.replica();
    failing
        .context
        .as_ref()
        .unwrap()
        .execute_batch("CREATE TEMP TABLE notes (id INTEGER)")
        .unwrap();
    let mut closed = fixture.replica();
    closed.context = None;
    for replica in [&mut failing, &mut closed] {
        let refused = replica
            .read("notes.page", &json!({"project":"pj-imported"}))
            .unwrap_err();
        assert_eq!(refused.code, "store_unavailable");
    }
    for (params, code) in [
        (json!({"project":"pj-never"}), "project_unknown"),
        (json!({"project":PROJECT,"type":"memo"}), "invalid_params"),
        (json!({"project":PROJECT,"limit":101}), "invalid_params"),
    ] {
        assert_eq!(replica.read("notes.page", &params).unwrap_err().code, code);
    }
}

#[tokio::test]
async fn a_watch_follows_projects_workspaces_and_the_person() {
    let mut replica = super::tests::replica(None);
    let mut watch = replica
        .subscribe(
            "direct".into(),
            &json!({"projects":[PROJECT],"workspaces":["ws-1"],"global":true}),
        )
        .unwrap();
    let first = watch.recv().await.unwrap().unwrap();
    assert_eq!(first["kind"], "resync");
    assert_eq!(
        (
            first["sessions"].clone(),
            first["projects"].clone(),
            first["workspaces"].clone(),
            first["global"].clone()
        ),
        (json!([]), json!([PROJECT]), json!(["ws-1"]), json!(true))
    );
    replica
        .watches
        .publish(Change::project_memories("pj-other"));
    replica.watches.publish(Change::project_memories(PROJECT));
    let notice = watch.recv().await.unwrap().unwrap();
    assert_eq!(
        (
            notice["kind"].clone(),
            notice["level"].clone(),
            notice["owner"].clone()
        ),
        (json!("memories"), json!("project"), json!(PROJECT))
    );
    replica.watches.publish(Change::Memories {
        level: "workspace".into(),
        owner: "ws-1".into(),
    });
    assert_eq!(watch.recv().await.unwrap().unwrap()["owner"], "ws-1");
    replica.watches.publish(Change::global_memories());
    assert_eq!(watch.recv().await.unwrap().unwrap()["owner"], "self");
    replica.watches.publish(Change::Dreamer {
        project: PROJECT.into(),
    });
    let dreamer = watch.recv().await.unwrap().unwrap();
    assert_eq!(
        (dreamer["kind"].clone(), dreamer["project"].clone()),
        (json!("dreamer"), json!(PROJECT))
    );
    replica.watches.publish(Change::Notes {
        project: PROJECT.into(),
        session: Some(head()),
    });
    let notes = watch.recv().await.unwrap().unwrap();
    assert_eq!(
        (notes["kind"].clone(), notes["session"].clone()),
        (json!("notes"), json!(head()))
    );
    // A session change reaches only watches of that session.
    replica.watches.changed(head());
    replica.watches.publish(Change::Dreamer {
        project: PROJECT.into(),
    });
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "dreamer");
}

#[tokio::test]
async fn a_watch_resumed_from_its_cursor_hears_each_owner_change_once() {
    let mut replica = super::tests::replica(None);
    let params = json!({"sessions":[head()],"projects":[PROJECT]});
    let mut watch = replica.subscribe("direct".into(), &params).unwrap();
    let cursor = watch.recv().await.unwrap().unwrap()["cursor"].clone();
    drop(watch);
    replica.watches.publish(Change::project_memories(PROJECT));
    replica.watches.publish(Change::Dreamer {
        project: "pj-other".into(),
    });
    replica.watches.publish(Change::project_memories(PROJECT));
    replica.watches.changed(head());
    let mut resumed = params.clone();
    resumed["cursor"] = cursor;
    let mut watch = replica.subscribe("direct".into(), &resumed).unwrap();
    let first = watch.recv().await.unwrap().unwrap();
    assert_eq!(
        (first["kind"].clone(), first["sessions"].clone()),
        (json!("changes"), json!([head()]))
    );
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "memories");
    // More owner changes than the queue holds: start over.
    for index in 0..20 {
        replica.watches.publish(Change::project_memories(PROJECT));
        replica.watches.publish(Change::Notes {
            project: PROJECT.into(),
            session: Some(SessionRef::new("r", "h", index.to_string())),
        });
    }
    let mut late = params.clone();
    late["cursor"] = first["cursor"].clone();
    let mut watch = replica.subscribe("other".into(), &late).unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    for (params, field) in [
        (json!({}), "sessions"),
        (json!({"sessions":[]}), "sessions"),
        (json!({"projects":[PROJECT, PROJECT]}), "projects"),
        (json!({"projects":[""]}), "projects"),
        (json!({"global":"yes"}), "global"),
    ] {
        let refusal = replica.subscribe("direct".into(), &params).err().unwrap();
        assert_eq!(refusal.detail, Some(json!({"field": field})), "{params}");
    }
}

#[tokio::test]
async fn an_interrupted_watch_replay_cannot_lose_owner_changes() {
    let mut replica = super::tests::replica(None);
    let mut params =
        json!({"sessions":[head()],"projects":[PROJECT],"workspaces":["ws-a"],"global":true});
    let mut watch = replica.subscribe("direct".into(), &params).unwrap();
    params["cursor"] = watch.recv().await.unwrap().unwrap()["cursor"].clone();
    drop(watch);
    replica.watches.publish(Change::project_memories(PROJECT));
    replica.watches.changed(head());
    replica.watches.publish(Change::Memories {
        level: "workspace".into(),
        owner: "ws-a".into(),
    });
    replica.watches.publish(Change::global_memories());

    for boundary in 1..=4 {
        let mut watch = replica.subscribe("direct".into(), &params).unwrap();
        let mut owners = std::collections::BTreeSet::new();
        let mut resume = params.clone();
        for _ in 0..boundary {
            let frame = watch.recv().await.unwrap().unwrap();
            if let Some(level) = frame["level"].as_str() {
                owners.insert(level.to_owned());
            }
            resume["cursor"] = frame["cursor"].clone();
        }
        drop(watch);
        let mut watch = replica.subscribe("direct".into(), &resume).unwrap();
        while let Ok(Ok(Some(frame))) =
            tokio::time::timeout(std::time::Duration::ZERO, watch.recv()).await
        {
            if let Some(level) = frame["level"].as_str() {
                owners.insert(level.to_owned());
            }
        }
        assert_eq!(
            owners.into_iter().collect::<Vec<_>>(),
            ["global", "project", "workspace"],
            "disconnect after frame {boundary}"
        );
    }
}

#[tokio::test]
async fn the_modules_writers_tell_the_watch_what_they_changed() {
    let fixture = Fixture::new();
    let path = fixture.dir.path().join("context.db");
    let module = crate::module::Module::new(
        crate::entorhinal_changes::tests::Client::default(),
        crate::pass::Settings::default(),
        Some(crate::context_db::ContextDb::open(&path).unwrap()),
        None,
    );
    let db = module.context_store().unwrap().as_ref();
    let mut watch = module
        .app_read()
        .watch(
            "direct".into(),
            json!({"projects":[EMPTY, PROJECT],"global":true}),
        )
        .await
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    // The dreamer schedules a project's tasks.
    let engine = crate::dreamer::engine::Engine::new("ck-mc:test", crate::dreamer::tasks());
    let profile = Arc::new(crate::memory_profile::prompt_profile(None).unwrap());
    engine.see_project(
        db,
        EMPTY,
        "/nowhere",
        profile,
        &crate::dreamer::engine::Settings::default(),
        1,
    );
    let notice = tokio::time::timeout(std::time::Duration::from_secs(120), watch.recv())
        .await
        .expect("the module must wire the store's notifier to app watches")
        .unwrap()
        .unwrap();
    assert_eq!(
        (notice["kind"].clone(), notice["project"].clone()),
        (json!("dreamer"), json!(EMPTY))
    );
    // A summary publishes candidate facts and an observation about the person.
    let compartment = crate::summary::validate::ValidatedCompartment {
        sequence: 1,
        start_message: 1,
        end_message: 2,
        start_message_id: "m1".into(),
        end_message_id: "m2".into(),
        title: "Work".into(),
        content: "Did work.".into(),
        p1: None,
        p2: None,
        p3: None,
        p4: None,
        importance: None,
        episode_type: None,
    };
    let recall = crate::context_db::Recall {
        events: Vec::new(),
        primer: None,
        observations: vec![crate::context_db::ObservationSource {
            category: "USER_PREFERENCES".into(),
            content: "Likes tables.".into(),
            start_ordinal: 1,
            end_ordinal: 2,
            project_id: Some(PROJECT.into()),
            workspace_id: None,
            profile: None,
        }],
        project: None,
    };
    db.publish_summaries("opencode2", "s", &[compartment], None, &recall, T)
        .unwrap();
    let notice = tokio::time::timeout(std::time::Duration::from_secs(120), watch.recv())
        .await
        .expect("a committed observation must notify app watches")
        .unwrap()
        .unwrap();
    assert_eq!(
        (notice["kind"].clone(), notice["owner"].clone()),
        (json!("memories"), json!("self"))
    );
}

/// Loading files each stored session under its own project without asking the
/// others for it, and what a Setup changes afterwards is still a move.
#[test]
fn loading_the_stored_sessions_asks_no_other_project() {
    let dir = tempfile::tempdir().unwrap();
    let conn = Connection::open(dir.path().join("sessions.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE memory_contexts (
             runner TEXT NOT NULL, harness TEXT NOT NULL, session TEXT NOT NULL,
             context TEXT NOT NULL, PRIMARY KEY (runner, harness, session));
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 1999)
         INSERT INTO memory_contexts
         SELECT 'runner-' || (i % 2), 'opencode', 'chat-' || (i / 2),
                CASE i % 41 WHEN 0 THEN '{}' WHEN 1 THEN '{\"project_id\":\"\"}'
                ELSE json_object('project_id', 'project-' || (i % 60)) END FROM n;",
    )
    .unwrap();
    let mut one_by_one = super::sessions::Apps::default();
    let mut rows = conn
        .prepare("SELECT runner, harness, session, json_extract(context, '$.project_id') FROM memory_contexts")
        .unwrap();
    let rows = rows
        .query_map([], |row| {
            Ok((
                SessionRef::new(
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ),
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .unwrap();
    for row in rows {
        let (key, project) = row.unwrap();
        if let Some(project) = project.filter(|project| !project.is_empty()) {
            one_by_one.add(key, &project);
        }
    }
    let members =
        |apps: &super::sessions::Apps| -> std::collections::BTreeMap<String, HashSet<SessionRef>> {
            apps.projects
                .iter()
                .map(|(id, project)| (id.clone(), (*project.sessions).clone()))
                .collect()
        };
    let mut replica = super::tests::replica(None);
    replica.store = Some(Connection::open(dir.path().join("sessions.db")).unwrap());
    replica.load_projects();
    assert_eq!(members(&replica.apps), members(&one_by_one));
    assert_eq!(replica.apps.projects.len(), 60);
    assert_eq!(replica.apps.other_projects_asked, 0);

    let moved = SessionRef::new("runner-1", "opencode", "chat-1");
    assert!(replica.apps.projects["project-3"].sessions.contains(&moved));
    replica.session_seen(
        moved.clone(),
        "project-9".into(),
        "/work".into(),
        "head".into(),
    );
    assert!(!replica.apps.projects["project-3"].sessions.contains(&moved));
    assert!(replica.apps.projects["project-9"].sessions.contains(&moved));
}

/// A chat whose state isn't saved yet, or can't be read, is left out of the
/// list only until its state can be read.
#[test]
fn a_session_joins_the_list_once_its_state_can_be_read() {
    let fixture = Fixture::new();
    let conn = Connection::open(fixture.dir.path().join("sessions.db")).unwrap();
    let state: String = conn
        .query_row(
            "SELECT state FROM sessions WHERE session = 's-empty'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut replica = fixture.replica();
    let mut list = || {
        let params = json!({"project":EMPTY});
        sessions(&replica.read("sessions.page", &params).unwrap())
    };
    conn.execute("DELETE FROM sessions WHERE session = 's-empty'", [])
        .unwrap();
    assert!(list().is_empty());
    let save = |state: &str| {
        conn.execute(
            "INSERT OR REPLACE INTO sessions (runner, harness, session, state)
             VALUES ('thalamus-harness', 'opencode2', 's-empty', ?1)",
            [state],
        )
        .unwrap();
    };
    save("not a state");
    assert!(list().is_empty());
    save(&state);
    assert_eq!(list(), ["s-empty"]);
}
