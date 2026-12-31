use super::*;

#[tokio::test]
async fn give_up_keeps_a_memory_with_a_new_file_mapping() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    drop(old);
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");

    let dest = f.dest();
    let memory = count(&dest, "SELECT id FROM memories WHERE content='managed'");
    let revision = count(
        &dest,
        "SELECT revision FROM memories WHERE content='managed'",
    );
    // Choosing a file changes the mapping, not the memory's text or revision.
    dest.execute(
        "INSERT INTO memory_verifications(memory_id,file_path,verified_at,mapped_at,mapping_origin)
         VALUES (?1,'src/ownership.rs',0,2,'mapper')",
        [memory],
    )
    .unwrap();
    assert_eq!(
        count(
            &dest,
            "SELECT revision FROM memories WHERE content='managed'"
        ),
        revision
    );

    ask(&engine, "give_up").await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "given_up", "{status}");
    assert_eq!(
        status["left"],
        json!([{"kind":"memory","reason":"changed_since","count":1}])
    );
    assert_eq!(
        count(&dest, "SELECT id FROM memories WHERE content='managed'"),
        memory
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memory_verifications WHERE file_path='src/ownership.rs'"
        ),
        1
    );
}

#[tokio::test]
async fn give_up_preserves_every_authored_memory_field_even_at_the_copied_revision() {
    let f = Fixture::new();
    let old = f.legacy();
    let project = f.seed_one(&old, "managed", 1);
    let edits = [
        ("content", json!("Review the north gate first.")),
        ("category", json!("swe:project-rules")),
        ("importance", json!(92)),
        ("status", json!("archived")),
        ("expires_at", json!(4_000_000_000_000_i64)),
    ];
    for (offset, (field, _)) in edits.iter().enumerate() {
        memory(&old, offset as i64 + 2, &project, field, "active");
    }
    drop(old);
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");

    let dest = f.dest();
    let mut changed = Vec::new();
    for (field, value) in edits {
        let query =
            format!("SELECT id, revision, json_quote({field}) FROM memories WHERE content=?1");
        let (id, revision, before): (i64, i64, String) = dest
            .query_row(&query, [field], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_ne!(before, value.to_string(), "fixture must change {field}");
        dest.execute(
            &format!("UPDATE memories SET {field}=json_extract(?2,'$') WHERE id=?1"),
            params![id, value.to_string()],
        )
        .unwrap();
        changed.push((id, revision, field, value));
    }

    ask(&engine, "give_up").await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "given_up", "{status}");
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories WHERE content='managed'"
        ),
        0
    );
    for (id, revision, field, value) in changed {
        let query = format!("SELECT revision, json_quote({field}) FROM memories WHERE id=?1");
        let actual: (i64, String) = dest
            .query_row(&query, [id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap_or_else(|e| panic!("a memory with a changed {field} was not kept: {e}"));
        assert_eq!(actual, (revision, value.to_string()), "changed {field}");
    }
    assert!(
        status["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"memory","reason":"changed_since","count":4})),
        "{status}"
    );
    assert!(
        status["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"archived_memory","reason":"changed_since","count":1})),
        "{status}"
    );
}

#[tokio::test]
async fn account_classifies_an_identical_existing_primer_as_already_there() {
    let f = Fixture::new();
    let old = f.legacy();
    let folder = f.folder("managed");
    let key = directory_key(&folder);
    f.bind(&old, "pi", "primer-chat", &folder, &key);
    let insert = "INSERT INTO primers(project_path,question,answer,created_at,updated_at)
                  VALUES (?1,'Where is state saved?','In the local database.',1,1)";
    old.execute(insert, [&key]).unwrap();
    drop(old);
    let dest = f.dest();
    dest.execute(insert, ["pj-managed"]).unwrap();
    let existing = dest.last_insert_rowid();

    let engine = f.engine();
    start(&engine).await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "primer"), (1, 0, 1));
    assert!(status["left"]
        .as_array()
        .unwrap()
        .contains(&json!({"kind":"primer","reason":"already_there","count":1})));
    assert_eq!(count(&dest, "SELECT count(*) FROM primers"), 1);
    assert_eq!(
        count(
            &dest,
            "SELECT id FROM primers WHERE project_path='pj-managed'"
        ),
        existing
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM mc_import_origins WHERE source_table='primers'"
        ),
        0
    );
}

#[tokio::test]
async fn a_store_without_a_started_move_still_serves_programs_without_the_ledger() {
    let f = Fixture::new();
    drop(f.legacy());
    let needed = || {
        count(
            &f.dest(),
            "SELECT version FROM cortexkit_schema_needed WHERE namespace = 'context'",
        )
    };
    assert_eq!(needed(), 124);
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(needed(), 125);
}

#[tokio::test]
async fn switched_requires_an_unchanged_second_look() {
    let f = Fixture::new();
    drop(f.legacy());
    let engine = f.engine();
    start(&engine).await;
    let first = run(&engine).await;
    assert_eq!(first["state"], "ready");
    assert!(first.get("checked_at_ms").is_none());

    let refused = request(&engine, "switched", json!({"move_id":ID})).await;
    assert_eq!(refused.unwrap_err().code, "not_ready");
    assert_eq!(ask(&engine, "status").await["move"]["state"], "ready");
    let started = ask(&engine, "look_again").await;
    assert_eq!(started["move"]["state"], "running");
    assert!(started["move"].get("checked_at_ms").is_none());
    let refused = request(&engine, "switched", json!({"move_id":ID})).await;
    assert_eq!(refused.unwrap_err().code, "not_ready");
    let checked = run(&engine).await;
    assert_eq!(checked["state"], "ready");
    assert!(checked["checked_at_ms"].is_u64());
    assert_eq!(ask(&engine, "switched").await["move"]["state"], "switched");
}

#[tokio::test]
async fn went_back_is_terminal_and_replaying_it_does_not_pause_an_app_again() {
    use crate::personal::{Way, Work};

    let f = Fixture::new();
    drop(f.legacy());
    let engine = f.engine();
    let disconnect = |apps| request(&engine, "went_back", json!({"move_id":ID,"apps":apps}));
    assert_eq!(
        disconnect(json!(["opencode2"])).await.unwrap_err().code,
        "unknown_move"
    );
    request(&engine, "start", json!({"move_id":ID,"apps":["opencode2"]}))
        .await
        .unwrap();
    let error = disconnect(json!(["opencode2"])).await.unwrap_err();
    assert_eq!(error.code, "not_switched");
    assert_eq!(
        error.message,
        "The new plugin doesn't use this move's data yet."
    );
    assert_eq!(run(&engine).await["state"], "ready");
    ask(&engine, "look_again").await;
    assert_eq!(run(&engine).await["state"], "ready");
    ask(&engine, "switched").await;
    assert_eq!(
        disconnect(json!(["pi"])).await.unwrap_err().code,
        "request_conflict"
    );
    let went_back = disconnect(json!(["opencode2"])).await.unwrap();
    assert_eq!(went_back["move"]["state"], "went_back");
    assert!(went_back["move"]["went_back_at_ms"].is_i64());
    assert_eq!(went_back, ask(&engine, "status").await);
    assert_eq!(state::open_id(&f.dest()).unwrap(), None);

    for method in ["switched", "look_again", "give_up"] {
        let error = request(&engine, method, json!({"move_id":ID}))
            .await
            .unwrap_err();
        assert_eq!(error.code, "already_switched");
        assert!(error.message.contains("going back"));
    }
    for work in [Work::Nightly, Work::Summary, Work::Index] {
        assert_eq!(
            engine.background.way(true, "opencode2", work),
            Way::Unavailable
        );
        assert_eq!(engine.background.way(false, "opencode2", work), Way::Agents);
        assert_eq!(engine.background.way(true, "pi", work), Way::OwnApp);
        assert_eq!(
            f.engine().background.way(true, "opencode2", work),
            Way::Unavailable
        );
    }

    // Load and save the ledger again as other operations do when they write totals.
    let conn = f.dest();
    let totals = state::load(&conn, ID).unwrap().unwrap().totals;
    conn.execute(
        "UPDATE app_moves SET totals=?2 WHERE move_id=?1",
        params![ID, state::encode(&totals).unwrap()],
    )
    .unwrap();
    drop(conn);
    engine.background.setup(&f.db, "opencode2").unwrap();
    assert_eq!(went_back, disconnect(json!(["opencode2"])).await.unwrap());
    assert_eq!(
        f.engine().background.way(true, "opencode2", Work::Summary),
        Way::OwnApp
    );
}

#[tokio::test]
async fn two_disconnects_without_a_move_are_saved_per_app() {
    use crate::personal::{Way, Work};
    let f = Fixture::new();
    let engine = f.engine();
    for _ in 0..2 {
        for _ in 0..2 {
            assert_eq!(
                request(&engine, "went_back", json!({"apps":["pi"]}))
                    .await
                    .unwrap(),
                json!({"move":null})
            );
        }
        assert_eq!(
            engine.background.way(true, "pi", Work::Summary),
            Way::Unavailable
        );
        assert_eq!(
            f.engine().background.way(true, "pi", Work::Summary),
            Way::Unavailable
        );
        engine.background.setup(&f.db, "opencode2").unwrap();
        assert_eq!(
            engine.background.way(true, "pi", Work::Summary),
            Way::Unavailable
        );
        engine.background.setup(&f.db, "pi").unwrap();
        assert_eq!(
            f.engine().background.way(true, "pi", Work::Summary),
            Way::OwnApp
        );
    }
}

#[tokio::test]
async fn restarting_a_cut_off_project_releases_its_deleted_note_and_recopies_the_rest() {
    let f = Fixture::new();
    let old = f.legacy();
    let key = f.seed_one(&old, "managed", 1);
    old.execute(
        "INSERT INTO notes(type,project_path,content,created_at,updated_at) VALUES
         ('project',?1,'Remove this copy',1,1),('project',?1,'Keep this knowledge',1,1)",
        [&key],
    )
    .unwrap();
    drop(old);

    let engine = f.engine();
    start(&engine).await;
    advance_to(&f, &engine, "projects").await;
    let dest = f.dest();
    let record = state::load(&dest, ID).unwrap().unwrap();
    // Finish copying personal memories before interrupting the project copy.
    engine.advance(&record, &mut None).await.unwrap();
    let mut unit = super::super::units::next_project(&dest, ID)
        .unwrap()
        .unwrap();
    assert_eq!(unit.key.source, key);
    unit.state = "copying".into();
    super::super::units::put(&dest, ID, &unit).unwrap();
    {
        let copies = crate::import::copies::Copies::default();
        let snapshot = copies
            .take_current("cut-off", &f.old, &f.db)
            .unwrap()
            .unwrap();
        crate::import::project::copy_move_unit(
            &mut f.dest(),
            &snapshot,
            "pj-managed",
            crate::import::origins::MoveOwner {
                id: ID,
                kind: "project",
                source: &key,
            },
        )
        .unwrap();
    }
    // The batches reached disk but the worker did not checkpoint the unit.
    drop(engine);
    assert_eq!(count(&dest, "SELECT count(*) FROM notes"), 2);
    let previous_id = count(
        &dest,
        "SELECT id FROM notes WHERE content='Keep this knowledge'",
    );
    assert_eq!(
        dest.execute("DELETE FROM notes WHERE content='Remove this copy'", [])
            .unwrap(),
        1
    );

    let status = run(&f.engine()).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "note"), (2, 1, 1));
    assert!(status["left"]
        .as_array()
        .unwrap()
        .contains(&json!({"kind":"note","reason":"already_there","count":1})));
    assert_eq!(count(&dest, "SELECT count(*) FROM notes"), 1);
    assert_ne!(
        count(
            &dest,
            "SELECT id FROM notes WHERE content='Keep this knowledge'"
        ),
        previous_id
    );
}

#[tokio::test]
async fn second_look_removes_owned_rows_for_a_vanished_project() {
    let f = Fixture::new();
    let old = f.legacy();
    let vanished = f.seed_one(&old, "vanished", 1);
    f.seed_one(&old, "surviving", 2);
    let insert = "INSERT INTO notes(type,project_path,content,created_at,updated_at)
                  VALUES ('project',?1,?2,1,1)";
    old.execute(insert, [&vanished, "An old note"]).unwrap();
    let dest = f.dest();
    dest.execute(insert, ["pj-vanished", "An unrelated local note"])
        .unwrap();

    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM notes WHERE project_path='pj-vanished'"
        ),
        2
    );
    let surviving_id = count(
        &dest,
        "SELECT id FROM memories WHERE owner_id='pj-surviving'",
    );
    old.execute_batch(
        "DELETE FROM session_projects WHERE session_id='vanished';
                       DELETE FROM memories WHERE id=1;
                       DELETE FROM notes WHERE content='An old note';",
    )
    .unwrap();
    drop(old);

    assert_eq!(ask(&engine, "look_again").await["move"]["state"], "running");
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(status["projects"], json!({"done":1,"total":1}));
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories WHERE owner_id='pj-vanished'"
        ),
        0
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM notes WHERE content='An old note'"
        ),
        0
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM notes WHERE content='An unrelated local note'"
        ),
        1
    );
    assert_eq!(
        count(
            &dest,
            "SELECT id FROM memories WHERE owner_id='pj-surviving'"
        ),
        surviving_id
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM mc_import_origins WHERE namespace='pj-vanished'"
        ),
        0
    );
}
