use super::*;

fn seed_managed(f: &Fixture, old: &Connection) -> String {
    let key = f.seed_one(old, "managed", 1);
    for (id, text) in [
        (2, "Delete for good"),
        (3, "Refresh a vector"),
        (4, "Add a vector"),
    ] {
        memory(old, id, &key, text, "active");
    }
    old.execute_batch(
        "INSERT INTO memory_embeddings(memory_id,model_id,embedding) VALUES (3,'fixture',x'0000')",
    )
    .unwrap();
    key
}

fn change_dest(conn: &Connection) {
    conn.execute_batch("UPDATE memories SET content='Fonso correction',revision=revision+1 WHERE content='managed';
        DELETE FROM memories WHERE content='Delete for good';
        UPDATE memory_embeddings SET embedding=x'aaaa' WHERE memory_id=(SELECT id FROM memories WHERE content='Refresh a vector');
        INSERT INTO memory_embeddings(memory_id,model_id,embedding)
            SELECT id,'new-model',x'bbbb' FROM memories WHERE content='Add a vector';").unwrap();
}

fn already_there(status: &Value, count: u64) {
    assert!(
        status["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"memory","reason":"already_there","count":count})),
        "{status}"
    );
}

#[tokio::test]
async fn second_look_keeps_managed_corrections_and_deletions_even_with_new_vectors() {
    let f = Fixture::new();
    let old = f.legacy();
    let key = seed_managed(&f, &old);
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    let dest = f.dest();
    change_dest(&dest);
    let corrected = count(
        &dest,
        "SELECT id FROM memories WHERE content='Fonso correction'",
    );
    let old_vector_memory = count(
        &dest,
        "SELECT id FROM memories WHERE content='Refresh a vector'",
    );
    memory(&old, 5, &key, "An old project addition", "active");
    drop(old);
    assert_eq!(ask(&engine, "look_again").await["move"]["state"], "running");
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "memory"), (5, 3, 2));
    already_there(&status, 2);
    assert_eq!(
        count(
            &dest,
            "SELECT id FROM memories WHERE content='Fonso correction'"
        ),
        corrected
    );
    assert_ne!(
        count(
            &dest,
            "SELECT id FROM memories WHERE content='Refresh a vector'"
        ),
        old_vector_memory
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories WHERE content IN ('managed','Delete for good')"
        ),
        0
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM mc_import_origins WHERE source_table='memories' AND source_key IN ('1','2') AND app_move_id IS NULL"), 2);
}

#[tokio::test]
async fn give_up_ignores_new_and_changed_vectors_in_a_managed_project() {
    let f = Fixture::new();
    let old = f.legacy();
    seed_managed(&f, &old);
    drop(old);
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    let dest = f.dest();
    change_dest(&dest);
    ask(&engine, "give_up").await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "given_up", "{status}");
    assert_eq!(
        status["left"],
        json!([{"kind":"memory","reason":"changed_since","count":1}])
    );
    assert_eq!(
        contents(&dest),
        [(
            "pj-managed".into(),
            "Fonso correction".into(),
            "active".into()
        )]
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM memory_embeddings"), 0);
    assert!(f.fake.removed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_commit_only_project_does_not_need_an_import_unit() {
    let f = Fixture::new();
    let old = f.legacy();
    let key = f.seed_one(&old, "managed", 1);
    old.execute("DELETE FROM memories WHERE id=1", []).unwrap();
    old.execute(
        "INSERT INTO git_commits(sha,project_path,short_sha,message,committed_at,indexed_at)
         VALUES ('c1',?1,'c1','Paint the lanterns',1,1)",
        [&key],
    )
    .unwrap();
    drop(old);

    let engine = f.engine();
    start(&engine).await;
    let completed = run(&engine).await;
    assert_eq!(completed["state"], "ready", "{completed}");
    assert_eq!(completed["projects"]["total"], 0);
    assert_eq!(
        count(&f.dest(), "SELECT count(*) FROM git_commits WHERE sha='c1'"),
        0
    );
    assert!(!completed["account"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["kind"] == "commit"));
}

#[tokio::test]
async fn a_second_move_after_give_up_brings_the_vectors_of_commits_again() {
    let f = Fixture::new();
    let old = f.legacy();
    let key = f.seed_one(&old, "managed", 1);
    old.execute(
        "INSERT INTO git_commits(sha,project_path,short_sha,message,committed_at,indexed_at) VALUES ('c1',?1,'c1','Paint the lanterns',1,1)",
        [&key],
    )
    .unwrap();
    old.execute(
        "INSERT INTO git_commit_embeddings(sha,embedding,model_id,created_at) VALUES ('c1',x'0000803f','model',1)",
        [],
    )
    .unwrap();
    drop(old);
    let engine = f.engine();
    let vectors = "SELECT count(*) FROM git_commit_embeddings";
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    let dest = f.dest();
    assert_eq!(count(&dest, vectors), 1);
    ask(&engine, "give_up").await;
    assert_eq!(run(&engine).await["state"], "given_up");
    assert_eq!(count(&dest, vectors), 0);
    assert_eq!(count(&dest, "SELECT count(*) FROM mc_import_origins"), 0);

    request(
        &engine,
        "start",
        json!({"move_id":"mv_second","apps":["opencode2","pi"]}),
    )
    .await
    .unwrap();
    engine.resume().await;
    assert_eq!(count(&dest, vectors), 1);
}

#[tokio::test]
async fn an_initial_account_failure_reports_loss_once_and_never_resurrects_it() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    drop(old);
    let engine = f.engine();
    start(&engine).await;
    advance_to(&f, &engine, "checking").await;
    let dest = f.dest();
    assert_eq!(
        dest.execute("DELETE FROM memories WHERE content='managed'", [])
            .unwrap(),
        1
    );
    let failed = run(&engine).await;
    assert_eq!(failed["problem"]["code"], "account_open", "{failed}");
    start(&engine).await;
    let recovered = run(&engine).await;
    assert_eq!(recovered["state"], "ready", "{recovered}");
    assert_eq!(tally(&recovered, "memory"), (1, 0, 1));
    already_there(&recovered, 1);
    assert_eq!(count(&dest, "SELECT count(*) FROM memories"), 0);
}

#[tokio::test]
async fn second_account_releases_deleted_copies_even_in_an_unchanged_project() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    let other = f.seed_one(&old, "other", 2);
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    f.dest()
        .execute("DELETE FROM memories WHERE content='managed'", [])
        .unwrap();
    memory(&old, 3, &other, "Another project changed", "active");
    drop(old);
    ask(&engine, "look_again").await;
    let status = run(&f.engine()).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "memory"), (3, 2, 1));
    already_there(&status, 1);
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM memories WHERE owner_id='pj-managed'"
        ),
        0
    );
}

#[tokio::test]
async fn give_up_does_not_offer_projects_that_still_hold_memories_or_notes() {
    let f = Fixture::new();
    let old = f.legacy();
    let changed = f.seed_one(&old, "edited", 1);
    f.seed_one(&old, "with-note", 2);
    f.seed_one(&old, "empty", 3);
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    let dest = f.dest();
    dest.execute_batch("UPDATE memories SET content='Still needed',revision=revision+1 WHERE content='edited';
        INSERT INTO notes(type,project_path,content,created_at,updated_at) VALUES ('project','pj-with-note','New knowledge',1,1);
        INSERT INTO primers(project_path,question,answer,created_at,updated_at) VALUES ('pj-empty','What?','A primer alone',1,1);").unwrap();
    memory(
        &old,
        4,
        &changed,
        "Something added to the old project",
        "active",
    );
    drop(old);
    ask(&engine, "look_again").await;
    assert_eq!(run(&engine).await["state"], "ready");
    ask(&engine, "give_up").await;
    let status = run(&f.engine()).await;
    assert_eq!(status["state"], "given_up", "{status}");
    assert_eq!(
        status["left"],
        json!([{"kind":"project","reason":"changed_since","count":2}])
    );
    assert_eq!(*f.fake.removed.lock().unwrap(), ["pj-empty"]);
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories WHERE content='Still needed'"
        ),
        1
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM notes WHERE content='New knowledge'"
        ),
        1
    );
}

#[tokio::test]
async fn a_busy_copy_checkpoint_retries_without_removing_a_committed_batch() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    drop(old);
    let engine = f.engine();
    let busy_ms = |conn: &Connection| count(conn, "PRAGMA busy_timeout");
    assert_eq!(busy_ms(&state::work_writer(&f.db.path).unwrap()), 10_000);
    assert_eq!(busy_ms(&state::write(&f.db.path).unwrap()), 100);
    assert_eq!(busy_ms(&state::read(&f.db.path).unwrap()), 100);
    start(&engine).await;
    advance_to(&f, &engine, "projects").await;
    let row = state::load(&f.dest(), ID).unwrap().unwrap();
    engine.advance(&row, &mut None).await.unwrap(); // finish the person unit
    let expected = Arc::new(std::sync::atomic::AtomicI64::new(0));
    *f.fake.busy_checkpoint.lock().unwrap() = Some(Box::new({
        let expected = expected.clone();
        let path = f.db.path.clone();
        move || {
            let conn = state::read(&path).unwrap();
            expected.store(
                count(&conn, "SELECT id FROM memories WHERE content='managed'"),
                Ordering::SeqCst,
            );
        }
    }));
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert!(expected.load(Ordering::SeqCst) > 0);
    assert_eq!(
        count(&f.dest(), "SELECT id FROM memories WHERE content='managed'"),
        expected.load(Ordering::SeqCst)
    );
}
