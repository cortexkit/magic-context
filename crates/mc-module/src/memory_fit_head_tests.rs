use super::head_bytes_tests::{execute, head};
use super::*;
use serde_json::json;

#[tokio::test]
async fn fit_at_its_as_of_time_matches_a_real_head_and_mural() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, mut settings) = head(dir.path());
    let time = 1_700_000_000_000_i64;
    let context = serde_json::from_value(json!({
        "profile":{"state":"resolved", "candidates":[]},
        "project_id":"own",
        "workspace_id":"ws-fit",
        "stamp":null,
    }))
    .unwrap();
    session.set_memory_context(context);
    session.conditions.model =
        cortexkit_role_compaction::setup::ModelRef::new("anthropic", "claude-opus-5-5");
    session.conditions.accepts_images = Some(true);
    settings.mural_enabled = true;
    settings.memory_enabled = true;
    settings.memory_budget_tokens = 500;
    settings.profile_budget_tokens = 4000;
    execute(&session, &format!(
        "UPDATE memories SET status='permanent', safety_critical=1 WHERE id=1;
         UPDATE memories SET category='swe:constraints', origin_category='CONSTRAINTS' WHERE id=2;
         INSERT INTO memories (id,level,owner_id,category,origin_category,content,normalized_hash,
                               importance,first_seen_at,created_at,updated_at,last_seen_at) VALUES
          (10,'workspace','ws-fit','swe:constraints','CONSTRAINTS','A workspace rule.','ws-fit-10',60,1,1,1,{time}),
          (11,'project','own','swe:constraints','CONSTRAINTS','{}','fit-11',70,1,1,1,{time}),
          (12,'project','own','swe:constraints','CONSTRAINTS','An expired rule.','fit-12',75,1,1,1,{time}),
          (13,'project','own','swe:naming','NAMING','Use kebab-case for source files.','fit-13',65,1,1,1,{time});
         UPDATE memories SET expires_at={time} WHERE id=12;
         UPDATE memories SET overrides_memory_id=3 WHERE id=13;",
        "scope ".repeat(6000),
    ));
    let db = session.db.as_ref().unwrap().clone();
    db.with_connection(|conn| {
        for id in [1, 2, 11, 13] {
            let content: String =
                conn.query_row("SELECT content FROM memories WHERE id=?1", [id], |r| {
                    r.get(0)
                })?;
            conn.execute(
                "UPDATE memories SET mural_cue=?2,mural_cue_hash=?3 WHERE id=?1",
                rusqlite::params![
                    id,
                    format!("Fit cue {id}"),
                    crate::mural::content_hash(&content)
                ],
            )?;
        }
        Ok::<(), rusqlite::Error>(())
    })
    .unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let mut durable = session.durable();
    durable.preset = Some("head".into());
    store.save(&session.key, &durable).unwrap();
    store.keep_memory_context(&session.key, session.memory_context.clone().unwrap());
    let app = crate::app_read::AppRead::new(Some(store.path.clone()), Some(db.path.clone()));
    app.attach(crate::app_read::sessions::Attachment {
        config: Arc::new(settings.clone().into()),
        dreamer: None,
        gate: Arc::default(),
    });
    app.session_seen(&session.key, session.project.as_ref().unwrap(), "head");
    app.fit_probe(Some(time as u64)).await;
    let result = app
        .read(
            "memories.fit",
            json!({"project":"own","session":session.key}),
        )
        .await
        .unwrap();
    assert_eq!(result["counts"]["hidden"], 2);
    assert_eq!(result["current"], json!({"chosen_at_ms":null}));
    let rows = result["candidates"].as_array().unwrap();
    let ids = |state: &str| {
        rows.iter()
            .filter(|row| row["state"] == state)
            .map(|row| row["id"].as_i64().unwrap())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let as_of_ms = result["as_of_ms"].as_i64().unwrap();
    Session::at_fold_time(as_of_ms, || session.history_ops(&settings, false));
    let baseline = session.next_baseline.take().unwrap();
    assert_eq!(baseline.chosen_at_ms, Some(as_of_ms));
    let text_ids = baseline
        .m0
        .lines()
        .filter_map(|line| {
            line.strip_prefix('#')?
                .split_once(':')?
                .0
                .parse::<i64>()
                .ok()
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(text_ids, ids("shown"));
    assert_eq!(text_ids, [1, 2, 10, 13, 100].into_iter().collect());
    let mural_ids: String = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT memory_ids_json FROM mural_manifest WHERE project_path='own'",
                [],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<std::collections::BTreeSet<i64>>(&mural_ids).unwrap(),
        ids("on_mural")
    );
    assert_eq!(ids("on_mural"), [11].into_iter().collect());
}

#[tokio::test]
async fn fit_reports_no_fold_time_after_a_move_until_an_ordinary_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head(dir.path());
    let times = [1_700_000_000_000_i64, 1_700_000_000_001];
    Session::at_fold_time(times[0], || session.first_view_after_move(&settings, None)).unwrap();
    assert_eq!(session.baseline.as_ref().unwrap().chosen_at_ms, None);

    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    store.save(&session.key, &session.durable()).unwrap();
    let app = crate::app_read::AppRead::new(
        Some(store.path.clone()),
        Some(session.db.as_ref().unwrap().path.clone()),
    );
    app.attach(crate::app_read::sessions::Attachment {
        config: Arc::new(settings.clone().into()),
        dreamer: None,
        gate: Arc::default(),
    });
    app.session_seen(&session.key, session.project.as_ref().unwrap(), "head");
    let params = json!({"project":"own","session":session.key});
    let after_move = app.read("memories.fit", params.clone()).await.unwrap();
    assert_eq!(after_move["current"], json!({"chosen_at_ms":null}));

    execute(
        &session,
        "UPDATE memories SET content='Run the gate on Linux.' WHERE id=1",
    );
    app.notifier()
        .changed(crate::app_read::Change::project_memories("own"));
    session.fold_due = true;
    let (view, _) = Session::at_fold_time(times[1], || session.build(&settings, None, false, None));
    let view = view.expect("the changed memory gives the ordinary fold new head bytes");
    session.accept(view.clone());
    session.settle_unconfirmed(
        Some(&AppliedView::new(view.version, view.checksum.clone())),
        &[],
    );
    store.save(&session.key, &session.durable()).unwrap();
    let after_fold = app.read("memories.fit", params).await.unwrap();
    assert_eq!(after_fold["current"], json!({"chosen_at_ms":times[1]}));
}
