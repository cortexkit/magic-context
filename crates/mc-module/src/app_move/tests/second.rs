use super::*;

async fn move_to_ready(engine: &Arc<Engine>, id: &str, after_switch: bool) -> Value {
    request(
        engine,
        "start",
        json!({"move_id":id,"apps":["opencode2","pi"],"after_switch":after_switch}),
    )
    .await
    .unwrap();
    engine.resume().await;
    let status = request(engine, "status", json!({"move_id":id}))
        .await
        .unwrap()["move"]
        .clone();
    assert_eq!(status["state"], "ready", "{status}");
    status
}

async fn switch(engine: &Arc<Engine>, id: &str) {
    request(engine, "look_again", json!({"move_id":id}))
        .await
        .unwrap();
    engine.resume().await;
    assert_eq!(
        request(engine, "switched", json!({"move_id":id}))
            .await
            .unwrap()["move"]["state"],
        "switched"
    );
}

fn edit_old(conn: &Connection, id: i64, text: &str) {
    conn.execute("UPDATE memories SET content=?2, normalized_hash=?2,revision=revision+1,updated_at=updated_at+1 WHERE id=?1", params![id,text]).unwrap();
}

fn local_id(conn: &Connection, content: &str) -> i64 {
    conn.query_row("SELECT id FROM memories WHERE content=?1", [content], |r| {
        r.get(0)
    })
    .unwrap()
}

#[tokio::test]
async fn went_back_pauses_search_for_an_open_chat_until_its_next_setup() {
    use crate::{module::Module, pass::Settings, personal::tests as personal};
    use cortexkit_role_compaction::notice::{Conditions, NoticeRequest};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::ModelRef;
    use subc_protocol::scope::ScopeKind;

    let f = Fixture::new();
    let search = crate::search::background::test_support::Fixture::new(1);
    let module = Module::new(
        (*search.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&search.path).unwrap()),
        None,
    );
    let mut route = personal::route(f.dir.path(), "library", true, ScopeKind::Head);
    route.session = search.key.clone();
    let setup = || personal::setup("head").with_newest(search.client.cursor().unwrap());
    let mut engine = Engine::new(
        module.import_context().unwrap(),
        f.store.clone(),
        f.old.clone(),
        f.fake.clone(),
    );
    engine.background = module.personal_background();
    let engine = Arc::new(engine);

    module.setup(route.clone(), setup()).unwrap();
    module.idle(&search.key).await.unwrap();
    search.assert_rows(1);

    let reply = request(&engine, "went_back", json!({"apps":["pi"]}))
        .await
        .unwrap();
    assert_eq!(reply, json!({"move":null}));
    let second = crate::search::background::test_support::entries(2, "old")
        .pop()
        .unwrap();
    search.client.entries.lock().unwrap().push(second.clone());
    let conditions: Conditions = serde_json::from_value(json!({
        "model":ModelRef::new("fixture", "model"),"context_window":100000,
        "output_reserve":1000,"rules":ProviderRules::new(SignedParts::None, EditCost::Suffix),
        "now":2,"last_prompt_tokens":10
    }))
    .unwrap();
    let mut notice = NoticeRequest::new(1, conditions).with_newest(search.client.cursor().unwrap());
    notice.entries = vec![second];
    module.notice(&search.key, notice).unwrap();
    module.idle(&search.key).await.unwrap();
    search.assert_rows(1);

    module.setup(route, setup()).unwrap();
    module.idle(&search.key).await.unwrap();
    search.assert_rows(2);
}

#[tokio::test]
async fn the_open_chats_memory_watch_reports_the_second_moves_new_memory() {
    use crate::{module::Module, pass::Settings, personal::tests as personal};
    use std::time::Duration;
    use subc_protocol::scope::ScopeKind;

    let f = Fixture::new();
    let old = f.legacy();
    let project = f.seed_one(&old, "managed", 1);
    drop(old);
    let module = Module::new(
        personal::Runner::default(),
        Settings::default(),
        Some(ContextDb::open(&f.db.path).unwrap()),
        Some(crate::store::Store::open(&f.dir.path().join("sessions.db")).unwrap()),
    );
    let mut engine = Engine::new(
        module.import_context().unwrap(),
        f.store.clone(),
        f.old.clone(),
        f.fake.clone(),
    );
    engine.auto_start = false;
    let engine = Arc::new(engine);
    move_to_ready(&engine, ID, false).await;
    switch(&engine, ID).await;

    let mut route = personal::route(
        &f.dir.path().join("managed"),
        "an-open-chat",
        false,
        ScopeKind::Head,
    );
    route.project.as_mut().unwrap().id = "pj-managed".into();
    route.chat_scope = Some(Arc::new(crate::route::ChatScope::from_stamp(
        &personal::stamp(ScopeKind::Head, None).with_project_id(Some("pj-managed".into())),
    )));
    module
        .setup(route.clone(), personal::setup("head"))
        .unwrap();
    module.idle(&route.session).await.unwrap();
    let mut watch = module
        .app_watch(
            "reader".into(),
            json!({
                "sessions":[route.session],"projects":["pj-managed"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    let read = || {
        module.app_request(
            "memories.page",
            json!({"level":"project","owner":"pj-managed"}),
        )
    };
    let first = read().await.unwrap();
    let before = first["memories"].as_array().unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0]["content"], "managed");

    let old = Connection::open(&f.old).unwrap();
    memory(
        &old,
        2,
        &project,
        "Return the lantern before closing.",
        "active",
    );
    drop(old);
    move_to_ready(&engine, "another_move", false).await;

    let next = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let change = watch.recv().await.unwrap().unwrap();
            if change["kind"] != "changes" {
                break change;
            }
        }
    })
    .await
    .expect("the open chat's reader received no project change");
    assert_eq!(next["kind"], "memories", "{next}");
    assert_eq!(next["owner"], "pj-managed");
    let updated = read().await.unwrap();
    let added: Vec<_> = updated["memories"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] != before[0]["id"])
        .map(|row| row["content"].as_str().unwrap())
        .collect();
    assert_eq!(added, ["Return the lantern before closing."]);
}

#[tokio::test]
async fn receipts_without_source_stamps_keep_present_memories_and_record_equal_copies() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    f.seed_one(&old, "another-managed", 2);
    drop(old);
    let engine = f.engine();
    move_to_ready(&engine, ID, false).await;
    switch(&engine, ID).await;

    let dest = f.dest();
    dest.execute(
        "UPDATE memories SET status='archived' WHERE content='managed'",
        [],
    )
    .unwrap();
    let revisions = count(&dest, "SELECT sum(revision) FROM memories");
    dest.execute(
        "UPDATE mc_import_origins
         SET app_move_copy=json_remove(app_move_copy,'$.source_stamp','$.destination_fields')
         WHERE source_table='memories'",
        [],
    )
    .unwrap();
    let old = Connection::open(&f.old).unwrap();
    edit_old(&old, 2, "A different version with no common baseline");
    drop(old);
    let ready = move_to_ready(&engine, "mv_old_receipt", false).await;
    assert_eq!(
        count(&dest, "SELECT sum(revision) FROM memories"),
        revisions,
        "keep both present revisions"
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories WHERE content='managed' AND status='archived'"
        ),
        1
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories WHERE content='another-managed' AND status='active'"
        ),
        1
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM mc_import_origins
         WHERE source_table='memories' AND json_extract(app_move_copy,'$.source_stamp') IS NOT NULL
             AND json_extract(app_move_copy,'$.destination_fields') IS NOT NULL"
        ),
        1
    );
    assert!(
        ready["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"memory","reason":"moved_before","count":1})),
        "{ready}"
    );
}

#[tokio::test]
async fn second_move_amends_earlier_ids_and_keeps_cortexkit_corrections() {
    use crate::memory_writes::{mutate, Change, Operation, Writer};

    let f = Fixture::new();
    let old = f.legacy();
    let project = f.seed_one(&old, "managed", 90);
    edit_old(&old, 90, "An ordinary import's memory");
    crate::import::project::project(
        crate::import::wire::ProjectParams {
            import_id: ID.into(),
            project_id: "pj-managed".into(),
            folders: Vec::new(),
            old_projects: vec![project.clone()],
        },
        &f.old,
        f.db.clone(),
        &Default::default(),
    )
    .await
    .unwrap();
    let ordinary_id = local_id(&f.dest(), "An ordinary import's memory");
    memory(&old, 1, &project, "managed", "active");
    for (id, name) in [
        (2, "Forked text"),
        (3, "Archived locally"),
        (4, "Gone locally"),
        (5, "Gone from legacy"),
        (6, "Active on both sides"),
        (7, "Local edit only"),
        (8, "Locally deleted only"),
    ] {
        memory(&old, id, &project, name, "active");
    }
    old.execute("INSERT INTO notes(project_path,type,content,created_at,updated_at) VALUES (?1,'project','Old house note',1,1)", [&project]).unwrap();
    old.execute("INSERT INTO notes(project_path,type,content,created_at,updated_at) VALUES (?1,'project','Already dismissed locally',1,1)", [&project]).unwrap();
    old.execute("INSERT INTO notes(project_path,type,content,created_at,updated_at) VALUES (?1,'project','Local note to improve',1,1)", [&project]).unwrap();
    old.execute("INSERT INTO primers(project_path,question,answer,created_at,updated_at) VALUES (?1,'Which door?','The blue door',1,1)", [&project]).unwrap();
    old.execute("INSERT INTO primers(project_path,question,answer,created_at,updated_at) VALUES (?1,'Which room?','The kitchen',1,1)", [&project]).unwrap();
    old.execute("INSERT INTO user_memories(content,promoted_at,created_at,updated_at) VALUES ('My old preference',1,1,1)", []).unwrap();
    drop(old);
    let engine = f.engine();
    move_to_ready(&engine, ID, false).await;
    switch(&engine, ID).await;
    request(
        &engine,
        "went_back",
        json!({"move_id":ID,"apps":["opencode2","pi"]}),
    )
    .await
    .unwrap();
    let mut dest = f.dest();
    let memory_id = local_id(&dest, "managed");
    let personal_id = local_id(&dest, "My old preference");
    let note_id = count(&dest, "SELECT id FROM notes WHERE content='Old house note'");
    let primer_id = count(&dest, "SELECT id FROM primers WHERE question='Which door?'");
    dest.execute(
        "INSERT INTO memory_embeddings(memory_id,model_id,embedding) VALUES (?1,'mock',x'0000')",
        [memory_id],
    )
    .unwrap();
    let agent = Writer {
        harness: "opencode2",
        session: "managed-fonso",
        project: "pj-managed",
        authority: None,
        line: None,
    };
    for (before, after) in [
        ("Forked text", "Fonso's correction"),
        ("Local edit only", "Keep this local edit"),
    ] {
        let id = local_id(&dest, before);
        let rev = dest
            .query_row("SELECT revision FROM memories WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        mutate(
            &mut dest,
            &agent,
            &Change {
                operation: Operation::Update,
                targets: &[(id, rev)],
                content: Some(after),
                category: None,
                reason: None,
            },
        )
        .unwrap();
    }
    dest.execute_batch(
        "UPDATE memories SET status='archived' WHERE content='Archived locally';
         DELETE FROM memories WHERE content IN ('Gone locally','Locally deleted only');
         UPDATE notes SET status='dismissed' WHERE content='Already dismissed locally';
         UPDATE notes SET content='Better local note' WHERE content='Local note to improve';
         UPDATE primers SET answer='The conservatory' WHERE question='Which room?';",
    )
    .unwrap();
    drop(dest);
    let old = Connection::open(&f.old).unwrap();
    edit_old(&old, 1, "A refreshed skylight fact");
    edit_old(&old, 2, "Plugin's other correction");
    edit_old(&old, 3, "Plugin disagrees with archive");
    edit_old(&old, 4, "Do not resurrect this fact");
    edit_old(&old, 90, "No authority to amend the ordinary import");
    old.execute_batch("DELETE FROM memories WHERE id=5;
        UPDATE memories SET status='archived' WHERE id=6;
        UPDATE notes SET content='Revised house note', status='dismissed' WHERE content='Old house note';
        UPDATE notes SET content='Ignore this edit to a locally dismissed note' WHERE content='Already dismissed locally';
        UPDATE primers SET answer='The green door' WHERE question='Which door?';
        UPDATE user_memories SET content='My revised preference';").unwrap();
    memory(&old, 9, &project, "Brand new fact", "active");
    drop(old);

    let second = "mv_second";
    let status = move_to_ready(&engine, second, false).await;
    let dest = f.dest();
    assert_eq!(local_id(&dest, "A refreshed skylight fact"), memory_id);
    let updated_owner: String = dest.query_row(
        "SELECT app_move_id FROM mc_import_origins WHERE source_table='memories' AND source_key='1'",
        [], |r| r.get(0),
    ).unwrap();
    assert_eq!(updated_owner, second);
    assert_eq!(local_id(&dest, "My revised preference"), personal_id);
    assert_eq!(local_id(&dest, "An ordinary import's memory"), ordinary_id);
    assert_eq!(
        count(
            &dest,
            "SELECT id FROM notes WHERE content='Revised house note' AND status='dismissed'"
        ),
        note_id
    );
    assert_eq!(
        count(
            &dest,
            "SELECT id FROM primers WHERE answer='The green door'"
        ),
        primer_id
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM memories WHERE content IN ('Fonso''s correction','Gone from legacy','Keep this local edit') OR status='archived' AND content IN ('Archived locally','Active on both sides')"), 5);
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories WHERE content='Do not resurrect this fact'"
        ),
        0
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM memory_embeddings"), 0);
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'skylight'"
        ),
        1
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM memory_history WHERE memory_id=(SELECT id FROM memories WHERE content='A refreshed skylight fact')"), 1);
    assert!(
        status["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"memory","reason":"changed_in_both","count":3})),
        "{status}"
    );
    assert_eq!(tally(&status, "dismissed_note"), (1, 1, 0));
    assert_eq!(tally(&status, "memory"), (9, 4, 5));
    assert_eq!(tally(&status, "note"), (2, 1, 1));
    assert_eq!(tally(&status, "primer"), (2, 2, 0));
    assert!(
        status["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"memory","reason":"moved_before","count":1})),
        "{status}"
    );
    assert!(
        status["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"note","reason":"changed_in_both","count":1})),
        "{status}"
    );
    assert_eq!(tally(&status, "archived_memory"), (1, 1, 0));
    // Both stores were written, but the project worker could lose power before
    // checkpointing the unit. Reopen with just the committed batches in place.
    dest.execute(
        "UPDATE app_move_units SET state='copying' WHERE move_id=?1 AND kind='project'",
        [second],
    )
    .unwrap();
    dest.execute(
        "UPDATE app_moves SET state='running',step='projects' WHERE move_id=?1",
        [second],
    )
    .unwrap();
    drop(dest);

    let fresh = f.engine();
    let replayed = move_to_ready(&fresh, second, false).await;
    assert_eq!(status["account"], replayed["account"]);
    assert_eq!(status["left"], replayed["left"]);
    assert_eq!(local_id(&f.dest(), "A refreshed skylight fact"), memory_id);
    let replayed_owner: String = f.dest().query_row(
        "SELECT app_move_id FROM mc_import_origins WHERE source_table='memories' AND source_key='1'",
        [], |r| r.get(0),
    ).unwrap();
    assert_eq!(replayed_owner, second);
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM memory_history WHERE memory_id=(SELECT id FROM memories WHERE content='A refreshed skylight fact')"), 1);
    request(&fresh, "give_up", json!({"move_id":second}))
        .await
        .unwrap();
    fresh.resume().await;
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM memories WHERE content='Brand new fact'"
        ),
        0
    );
    assert_eq!(local_id(&f.dest(), "A refreshed skylight fact"), memory_id);
    let owner: String = f.dest().query_row("SELECT app_move_id FROM mc_import_origins WHERE source_table='memories' AND source_key='1'", [], |r| r.get(0)).unwrap();
    assert_eq!(owner, ID);
    let old = Connection::open(&f.old).unwrap();
    edit_old(&old, 1, "A third skylight correction");
    drop(old);
    move_to_ready(&fresh, "mv_third", true).await;
    assert_eq!(
        local_id(&f.dest(), "A third skylight correction"),
        memory_id
    );
    switch(&fresh, "mv_third").await;
    assert_eq!(
        request(
            &fresh,
            "went_back",
            json!({"move_id":"mv_third","apps":["opencode2","pi"]})
        )
        .await
        .unwrap()["move"]["state"],
        "went_back"
    );
}
