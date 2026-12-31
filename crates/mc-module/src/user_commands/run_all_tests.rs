use super::*;
use crate::user_commands::dreamer::RUN_ALL;

fn configured() -> Owner {
    let owner = Owner::new();
    let db = owner.module.context_store().unwrap();
    assert!(owner.module.dreamer_engine().unwrap().start(db, 1_000));
    dreamer_sees_the_project(&owner);
    owner
        .conn()
        .execute(
            "UPDATE dream_schedules SET schedule = '', next_due_at = NULL
          WHERE level = 'project' AND owner_id = ?1
            AND task NOT IN ('swe:classify-memories','swe:compress-cues')",
            [PROJECT],
        )
        .unwrap();
    owner
}

#[tokio::test]
async fn dreamer_run_all_preview_is_read_only_and_refuses_a_running_project() {
    let owner = configured();
    let conn = owner.conn();
    let version = || {
        conn.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let preview = owner.preview(RUN_ALL, project(), json!({})).await.unwrap();
    assert_eq!(version(), before);
    assert_eq!(preview["available"], true);
    assert_eq!(
        preview["facts"][0]["label"],
        "Rate how important memories are"
    );
    assert_eq!(
        preview["facts"][1]["label"],
        "Write notes for the picture of memories"
    );
    conn.execute(
        "INSERT INTO dream_locks(level,owner_id,holder,task,acquired_at,expires_at)
         VALUES ('project',?1,'other-run','swe:keeper',1,4102444800000)",
        [PROJECT],
    )
    .unwrap();
    let locked = owner.preview(RUN_ALL, project(), json!({})).await.unwrap();
    assert_eq!(locked["reason"], "locked");
    let denied = owner
        .run(
            RUN_ALL,
            project(),
            json!({}),
            locked["version"].as_str().unwrap(),
            "held",
        )
        .await
        .unwrap();
    assert_eq!(denied["outcome"], "locked");
    let fresh: i64 = conn
        .query_row(
            "SELECT count(*) FROM dream_schedules WHERE level = 'project'
                AND owner_id = ?1 AND next_due_at < 4102444800000",
            [PROJECT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fresh, 0, "a refusal must not reset any schedules");
    conn.execute("DELETE FROM dream_locks", []).unwrap();
    conn.execute("UPDATE dream_schedules SET next_due_at = next_due_at + 1 WHERE task = 'swe:classify-memories'", []).unwrap();
    let stale = owner
        .run(
            RUN_ALL,
            project(),
            json!({}),
            preview["version"].as_str().unwrap(),
            "stale",
        )
        .await
        .unwrap();
    assert_eq!(stale["outcome"], "preview_stale");
}

#[tokio::test]
async fn dreamer_run_all_preview_names_the_retry_and_expires_if_its_journal_changes() {
    let owner = configured();
    let conn = owner.conn();
    let (schedule, due): (String, i64) = conn
        .query_row(
            "SELECT schedule, next_due_at FROM dream_schedules
          WHERE owner_id = ?1 AND task = 'swe:classify-memories'",
            [PROJECT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let journal = json!([{"scheduled_run": {
        "schedule": schedule, "due_at": due - 120_000, "predecessor": null,
        "holder": "older-writer", "resume_at": due, "disposition": "retry_scheduled",
    }}])
    .to_string();
    conn.execute(
        "INSERT INTO dream_task_runs(task, kind, level, owner_id, profile, started_at,
                                     ended_at, outcome, input_tokens, batches_json)
         VALUES ('swe:classify-memories', 'classify-memories', 'project', ?1, 'swe', 1,
                 2, 'interrupted', 20, ?2)",
        params![PROJECT, journal],
    )
    .unwrap();
    let prior = conn.last_insert_rowid();
    let preview = owner.preview(RUN_ALL, project(), json!({})).await.unwrap();
    assert_eq!(
        preview["facts"][0]["label"],
        "Rate how important memories are (continues)"
    );
    assert_eq!(
        preview["facts"][1]["label"],
        "Write notes for the picture of memories"
    );
    conn.execute("UPDATE dream_task_runs SET batches_json = json_remove(batches_json, '$[0].scheduled_run.resume_at') WHERE id = ?1", [prior]).unwrap();
    let stale = owner
        .run(
            RUN_ALL,
            project(),
            json!({}),
            preview["version"].as_str().unwrap(),
            "changed-retry",
        )
        .await
        .unwrap();
    assert_eq!(stale["outcome"], "preview_stale");
}

#[tokio::test]
async fn dreamer_run_all_samples_from_the_handler() {
    let owner = configured();
    let described = owner.call("commands.describe", json!({})).await.unwrap();
    let command = described["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|cmd| cmd["id"] == RUN_ALL)
        .unwrap()
        .clone();
    let (preview, started) = owner
        .apply(RUN_ALL, project(), json!({}), "sample-run-all")
        .await;
    assert_eq!(started["outcome"], "started");
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let settled: i64 = owner.conn().query_row(
                "SELECT count(*) FROM dream_schedules WHERE level='project' AND owner_id=?1
                  AND task IN ('swe:classify-memories','swe:compress-cues') AND last_status IS NOT NULL",
                [PROJECT], |row| row.get(0),
            ).unwrap();
            if settled == 2 { break }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("both tasks must settle through the scheduler after Run");
    let samples = BTreeMap::from([
        ("command.json".into(), command),
        ("preview.json".into(), preview),
        ("run-started.json".into(), started),
    ])
    .into_iter()
    .map(|(name, body)| {
        (
            name,
            format!("{}\n", serde_json::to_string_pretty(&body).unwrap()),
        )
    })
    .collect();
    let output = std::env::var_os("MC_DREAMER_RUN_ALL_SAMPLES").map(std::path::PathBuf::from);
    let checked = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/mc-user-commands-dreamer-run-all-v2");
    check_sample_bytes(
        output.as_deref().unwrap_or(&checked),
        &samples,
        output.is_some(),
    );
}
