use super::*;

#[tokio::test]
async fn move_from_schema_95_backs_up_without_writing_the_old_file() {
    let f = Fixture::new();
    let old = Connection::open(&f.old).unwrap();
    old.execute_batch(
        &include_str!("../../../testdata/context-schema-95.sql").replace(":applied_at", "0"),
    )
    .unwrap();
    f.seed_one(&old, "managed", 1);
    old.execute("INSERT INTO user_memories(content,promoted_at,created_at,updated_at) VALUES ('Old personal fact',1,1,1)", []).unwrap();
    drop(old);
    let original = std::fs::read(&f.old).unwrap();
    let engine = f.engine();
    let started = start(&engine).await;
    assert_eq!(started["move"]["old_store"]["schema"], 95);
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "memory"), (2, 2, 0));
    assert_eq!(std::fs::read(&f.old).unwrap(), original);
}

#[tokio::test]
async fn move_retries_unavailable_listing_but_does_not_read_it_as_an_empty_list() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    drop(old);
    let good = f.fake.chats.lock().unwrap().remove("pi").unwrap();
    let engine = f.engine();
    start(&engine).await;
    let task = tokio::spawn({
        let engine = engine.clone();
        async move { engine.resume().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        loop {
            let status = ask(&engine, "status").await;
            if f.fake.listing_refused.load(Ordering::SeqCst) {
                break;
            }
            assert!(
                matches!(
                    status["move"]["step"].as_str(),
                    Some("copying_store" | "listing")
                ),
                "{status}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(ask(&engine, "status").await["move"]["step"], "listing");
        assert_eq!(count(&f.dest(), "SELECT count(*) FROM memories"), 0);
        f.fake.chats.lock().unwrap().insert("pi", good);
        task.await.unwrap();
    })
    .await
    .unwrap();
    let status = ask(&engine, "status").await;
    assert_eq!(status["move"]["state"], "ready", "{status}");
    assert_eq!(tally(&status["move"], "chat"), (1, 0, 1));
    assert_eq!(tally(&status["move"], "memory"), (1, 1, 0));
}
