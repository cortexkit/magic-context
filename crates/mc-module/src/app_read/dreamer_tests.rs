use super::dreamer::schedule;
use super::fixture_tests::{Fixture, EMPTY, FORMS, FUTURE, PROJECT, T, ZONE};
use super::*;

const NEW_SKIP: &str =
    "Skipped because this project has two folders. Memory keeper works only for projects with one.";
const OLD_SKIP: &str = "no code-reading tools: no module provides tool-provider/v1";

fn skipped_status_fixture(fixture: &Fixture) -> Value {
    let conn = fixture.context();
    for (task, error) in [("swe:keeper", NEW_SKIP), ("swe:verify", OLD_SKIP)] {
        conn.execute(
            "INSERT INTO dream_schedules (level, owner_id, task, schedule, last_status, last_error)
             VALUES ('project', ?1, ?2, '0 6 * * *', 'skipped', ?3)",
            rusqlite::params![EMPTY, task, error],
        )
        .unwrap();
    }
    fixture
        .replica()
        .read("dreamer.status", &json!({"project": EMPTY}))
        .unwrap()
}

#[test]
fn old_skip_has_only_error_in_dreamer_status() {
    let status = skipped_status_fixture(&Fixture::new());
    assert_eq!(
        status["tasks"][1]["last"],
        json!({"status":"skipped", "error":OLD_SKIP})
    );
}

#[test]
fn failed_task_with_a_skip_prefix_has_no_person_reason() {
    let fixture = Fixture::new();
    fixture
        .context()
        .execute(
            "INSERT INTO dream_schedules (level, owner_id, task, schedule, last_status, last_error)
         VALUES ('project', ?1, 'swe:keeper', '0 6 * * *', 'failed', ?2)",
            rusqlite::params![EMPTY, NEW_SKIP],
        )
        .unwrap();
    let status = fixture
        .replica()
        .read("dreamer.status", &json!({"project": EMPTY}))
        .unwrap();
    assert_eq!(
        status["tasks"][0]["last"],
        json!({
            "status": "failed", "failure_class": "store", "error": NEW_SKIP,
        })
    );
}

#[test]
fn samples_v40_skip_reasons() {
    let name = "dreamer-status-skipped";
    let mut result = skipped_status_fixture(&Fixture::new());
    result["as_of_ms"] = json!(T);
    let sample = json!({"name":name,"request":{"method":"dreamer.status","params":{"project":EMPTY}},"response":{"result":result}});
    let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = super::tests::tagged_json_samples(&testdata.join("mc-app-read-samples-v39"));
    assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    super::tests::check_tagged_samples(&testdata, "v40", samples);
}

#[test]
fn a_schedule_takes_a_form_only_when_its_cron_is_exactly_that_form() {
    let zone = Some(ZONE);
    for (cron, form) in [
        ("0 * * * *", json!({"every":"hour","minute":0})),
        ("45 * * * *", json!({"every":"hour","minute":45})),
        ("0 6 * * *", json!({"every":"day","at":"06:00"})),
        ("5 23 * * *", json!({"every":"day","at":"23:05"})),
        (
            "30 4 * * 1-5",
            json!({"every":"week","days":["mon","tue","wed","thu","fri"],"at":"04:30"}),
        ),
        // Sunday is 0 or 7, and the days come out in week order.
        (
            "0 4 * * 0",
            json!({"every":"week","days":["sun"],"at":"04:00"}),
        ),
        (
            "0 4 * * 7,3,1",
            json!({"every":"week","days":["mon","wed","sun"],"at":"04:00"}),
        ),
        (
            "0 9 * * 5-7",
            json!({"every":"week","days":["fri","sat","sun"],"at":"09:00"}),
        ),
    ] {
        let mut expected = form;
        expected["time_zone"] = json!(ZONE);
        assert_eq!(schedule(cron, zone), expected, "{cron}");
    }
    for cron in [
        "*/15 * * * *",
        "0 */2 * * *",
        "0,30 * * * *",
        "0 6,18 * * *",
        "0 6 1 * *",
        "0 6 * 1 *",
        "0 6 * * 1/2",
        "0 6 * * */2",
        "0 6 * * 5-1",
        "60 * * * *",
        "0 24 * * *",
        "0 6 * * 8",
        "* * * * *",
        "0 6 * *",
        "",
    ] {
        assert_eq!(
            schedule(cron, zone),
            json!({"cron": cron, "time_zone": ZONE}),
            "{cron}"
        );
    }
    // A machine whose zone can't be named sends none.
    assert_eq!(
        schedule("0 6 * * *", None),
        json!({"every":"day","at":"06:00"})
    );
}

#[test]
fn status_shows_the_lock_each_task_and_its_last_run() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let status = replica
        .read("dreamer.status", &json!({"project":PROJECT}))
        .unwrap();
    assert_eq!(status["enabled"], true);
    assert_eq!(status["config_source"], "user");
    assert_eq!(status["health"], "ok");
    assert_eq!(
        status["lock"],
        json!({"task":"swe:classify-memories","since":1_700_007_200_000_i64,"run_id":3})
    );
    assert_eq!(
        status["tasks"][0],
        json!({
            "task": "swe:classify-memories",
            "kind": "classify-memories",
            "title": "Classify memories",
            "description": "Sets each new memory's kind and importance, which decide where it appears in the prompt.",
            "enabled": true,
            "schedule": {"every": "day", "at": "06:00", "time_zone": ZONE},
            "next_due_at": FUTURE,
            "overdue": false,
            "last": {"status": "applied", "at": 1_700_003_690_000_i64},
            "failures_in_a_row": 0,
        })
    );
    assert_eq!(
        status["tasks"][1],
        json!({
            "task": "swe:compress-cues",
            "kind": "compress-cues",
            "title": "Shorten memory cues",
            "description": "Writes the short cue of each memory that the memory mural shows.",
            "enabled": true,
            "schedule": {"cron": "15 */2 * * *", "time_zone": ZONE},
            "next_due_at": 1_700_010_000_000_i64,
            "overdue": true,
            "last": {"status": "failed", "at": 1_700_000_060_000_i64, "failure_class": "model", "error": "provider returned 500"},
            "failures_in_a_row": 1,
        })
    );
    let forms = replica
        .read("dreamer.status", &json!({"project":FORMS}))
        .unwrap();
    assert_eq!(forms["tasks"][0]["schedule"]["every"], "hour");
    assert_eq!(forms["tasks"][1]["schedule"]["every"], "week");
    // No run and no profile in this process: the kind is not known, and
    // neither are its words.
    assert!(forms["tasks"][0].get("kind").is_none());
    assert!(forms["tasks"][0].get("title").is_none());
    assert!(forms["tasks"][0].get("description").is_none());
    assert!(forms["tasks"][0].get("last").is_none());
    assert!(forms.get("lock").is_none());
    let empty = replica
        .read("dreamer.status", &json!({"project":EMPTY}))
        .unwrap();
    assert_eq!(
        (empty["tasks"].clone(), empty["health"].clone()),
        (json!([]), json!("ok"))
    );
    assert_eq!(
        replica
            .read("dreamer.status", &json!({"project":"pj-never"}))
            .unwrap_err()
            .code,
        "project_unknown"
    );
}

fn empty_project_status(replica: &mut Replica) -> Value {
    let status = replica
        .read("dreamer.status", &json!({"project": EMPTY}))
        .unwrap();
    assert_eq!(status["tasks"], json!([]));
    status
}

#[test]
fn status_project_inclusion_defaults_to_every_project() {
    let fixture = Fixture::new();
    for mut replica in [
        fixture.replica(),
        fixture.replica_with_user_config(json!({})),
    ] {
        let status = empty_project_status(&mut replica);
        assert_eq!(status["enabled"], true);
        assert_eq!(status["included"], true);
    }
}

#[test]
fn status_project_inclusion_lists_a_project_without_schedules() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica_with_user_config(json!({"dreamer":{"projects":[EMPTY]}}));
    let status = empty_project_status(&mut replica);
    assert_eq!(status["enabled"], true);
    assert_eq!(status["included"], true);
}

#[test]
fn status_project_inclusion_excludes_an_unlisted_project() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica_with_user_config(json!({"dreamer":{"projects":[PROJECT]}}));
    let status = empty_project_status(&mut replica);
    assert_eq!(status["enabled"], true);
    assert_eq!(status["included"], false);
}

#[test]
fn status_project_inclusion_is_absent_without_attached_settings() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let attachment = replica.apps.attached.take();
    let status = empty_project_status(&mut replica);
    assert!(status.get("enabled").is_none());
    assert!(status.get("included").is_none());
    replica.apps.attached = attachment;
    assert_eq!(empty_project_status(&mut replica)["included"], true);
}

#[test]
fn status_project_inclusion_still_reads_the_list_when_disabled() {
    let fixture = Fixture::new();
    for (listed, expected) in [(EMPTY, true), (PROJECT, false)] {
        let mut replica = fixture
            .replica_with_user_config(json!({"dreamer":{"disable":true,"projects":[listed]}}));
        let status = empty_project_status(&mut replica);
        assert_eq!(status["enabled"], false);
        assert_eq!(status["included"], expected);
    }
}

#[test]
fn a_task_of_a_kind_the_module_does_not_word_has_no_title_or_description() {
    let fixture = Fixture::new();
    fixture
        .context()
        .execute_batch(&format!(
            "INSERT INTO dream_schedules (level, owner_id, task, schedule, next_due_at, last_run_at,
                 last_status, last_error, failures)
               VALUES ('project', '{FORMS}', 'swe:future-task', '0 6 * * *', {FUTURE}, NULL, NULL, NULL, 0);
             INSERT INTO dream_task_runs (id, task, kind, level, owner_id, profile, started_at, ended_at,
                 outcome, failure_class, error, input_tokens, output_tokens, proposed, applied,
                 dropped_json, batches_json)
               VALUES (40, 'swe:future-task', 'future-task', 'project', '{FORMS}', 'memory-swe',
                       1700000000000, 1700000060000, 'applied', NULL, NULL, 0, 0, 0, 0, NULL, NULL);"
        ))
        .unwrap();
    let mut replica = fixture.replica();
    let forms = replica
        .read("dreamer.status", &json!({"project":FORMS}))
        .unwrap();
    let task = forms["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task"] == "swe:future-task")
        .unwrap();
    assert_eq!(task["kind"], "future-task");
    assert!(task.get("title").is_none(), "{task}");
    assert!(task.get("description").is_none(), "{task}");
}

/// Every kind with a default schedule, and every kind the dreamer runs, has
/// a title and a description for the apps, so a new task can't ship
/// without them.
#[test]
fn every_task_kind_the_module_knows_has_its_words() {
    let run: Vec<&str> = crate::dreamer::tasks()
        .iter()
        .map(|task| task.kind())
        .collect();
    assert!(!run.is_empty());
    for kind in crate::dreamer::engine::scheduled_kinds().chain(run) {
        let words = crate::dreamer::engine::task_words(kind);
        assert!(
            words.is_some_and(|(title, description)| !title.is_empty() && !description.is_empty()),
            "{kind} has no title and description"
        );
    }
    assert_eq!(crate::dreamer::engine::task_words("future-task"), None);
}

#[test]
fn health_is_failing_after_three_failures_and_waiting_while_an_account_limit_holds() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    conn.execute_batch(&format!(
        "UPDATE dream_schedules SET last_status = 'waiting', last_error = 'rate_limited'
           WHERE owner_id = '{PROJECT}' AND task = 'swe:classify-memories';
         INSERT INTO dream_task_runs (id, task, kind, level, owner_id, profile, started_at, ended_at, outcome, error, batches_json)
           VALUES (4, 'swe:classify-memories', 'classify-memories', 'project', '{PROJECT}', 'memory-swe',
                   1700009000000, 1700009001000, 'waiting', 'rate_limited',
                   '[{{\"wait_until\":{FUTURE},\"code\":\"rate_limited\"}}]');
         DELETE FROM dream_locks;"
    ))
    .unwrap();
    let mut replica = fixture.replica();
    let status = replica
        .read("dreamer.status", &json!({"project":PROJECT}))
        .unwrap();
    assert_eq!(status["health"], "waiting");
    assert_eq!(status["tasks"][0]["waiting_until"], FUTURE);
    assert_eq!(
        status["tasks"][0]["last"],
        json!({"status":"waiting","at":1_700_009_001_000_i64,"error":"rate_limited"})
    );
    assert!(status.get("lock").is_none());
    conn.execute(
        "UPDATE dream_schedules SET failures = 3 WHERE task = 'swe:compress-cues'",
        [],
    )
    .unwrap();
    let status = replica
        .read("dreamer.status", &json!({"project":PROJECT}))
        .unwrap();
    assert_eq!(status["health"], "failing");
    // A failure with no failed run behind it: the store refused the lock.
    conn.execute_batch(
        "UPDATE dream_schedules SET last_status = 'failed', last_error = 'locking the project failed: busy'
           WHERE task = 'swe:classify-memories'",
    )
    .unwrap();
    let status = replica
        .read("dreamer.status", &json!({"project":PROJECT}))
        .unwrap();
    assert_eq!(status["tasks"][0]["last"]["failure_class"], "store");
    // A lapsed lock is no lock.
    conn.execute_batch(&format!(
        "INSERT INTO dream_locks VALUES ('project', '{PROJECT}', 'other', 'swe:compress-cues', 1, 2)"
    ))
    .unwrap();
    assert!(replica
        .read("dreamer.status", &json!({"project":PROJECT}))
        .unwrap()
        .get("lock")
        .is_none());
}

#[test]
fn status_takes_kinds_and_switches_from_the_profile_the_engine_holds() {
    let fixture = Fixture::new();
    let db = crate::context_db::ContextDb::open(&fixture.dir.path().join("context.db")).unwrap();
    let engine = Arc::new(crate::dreamer::engine::Engine::new(
        "ck-mc:test",
        crate::dreamer::tasks(),
    ));
    let profile = Arc::new(crate::memory_profile::legacy_swe());
    let mut settings = crate::dreamer::engine::Settings::default();
    settings
        .schedules
        .insert("compress-cues".into(), String::new());
    engine.see_project(&db, EMPTY, "/nowhere", profile, &settings, 1);
    assert_eq!(
        engine.declared(EMPTY, "swe:classify-memories"),
        Some(("classify-memories".into(), true))
    );
    assert_eq!(engine.declared(EMPTY, "swe:no-such-task"), None);
    assert_eq!(engine.declared("pj-unseen", "swe:classify-memories"), None);
    let mut replica = fixture.replica();
    replica.apps.attached.as_mut().unwrap().dreamer = Some(engine);
    let status = replica
        .read("dreamer.status", &json!({"project":EMPTY}))
        .unwrap();
    let tasks = status["tasks"].as_array().unwrap();
    assert_eq!(
        tasks
            .iter()
            .map(|task| task["kind"].clone())
            .collect::<Vec<_>>(),
        [
            json!("classify-memories"),
            json!("compress-cues"),
            json!("curate"),
            json!("maintain-docs"),
            json!("map-memories"),
            json!("reflect-events"),
            json!("refresh-primers"),
            json!("verify"),
            json!("verify-broad")
        ]
    );
    assert_eq!(tasks[0]["kind"], "classify-memories");
    assert_eq!(tasks[0]["schedule"]["every"], "day");
    // The person switched compress-cues off: it has no schedule.
    assert_eq!(
        (tasks[1]["kind"].clone(), tasks[1]["enabled"].clone()),
        (json!("compress-cues"), json!(false))
    );
    assert!(tasks[1].get("schedule").is_none());
    assert!(tasks[1].get("next_due_at").is_none());
    assert_eq!(tasks[2]["kind"], "curate");
    assert_eq!(tasks[2]["schedule"]["every"], "week");
    assert_eq!(
        (tasks[4]["kind"].clone(), tasks[4]["enabled"].clone()),
        (json!("map-memories"), json!(true))
    );
}

#[test]
fn runs_page_newest_first_with_what_each_run_changed() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let first = replica
        .read("dreamer.runs", &json!({"project":PROJECT,"limit":2}))
        .unwrap();
    let runs = first["runs"].as_array().unwrap();
    assert_eq!(
        runs.iter().map(|run| run["id"].clone()).collect::<Vec<_>>(),
        [json!(3), json!(2)]
    );
    assert_eq!(runs[0]["outcome"], "running");
    assert!(runs[0].get("ended_at").is_none() && runs[0].get("duration_ms").is_none());
    assert_eq!(
        runs[1],
        json!({
            "id": 2,
            "task": "swe:classify-memories",
            "kind": "classify-memories",
            "started_at": 1_700_003_600_000_i64,
            "ended_at": 1_700_003_690_000_i64,
            "duration_ms": 90_000,
            "outcome": "applied",
            "tokens": {"input": 5400, "output": 800},
            "proposed": 3,
            "applied": 1,
            "changes": {"written": 1, "merged": 0, "archived": 0},
            "models": ["anthropic/claude-haiku-4-5", "openai/gpt-5-mini"],
        })
    );
    let second = replica
        .read(
            "dreamer.runs",
            &json!({"project":PROJECT,"limit":2,"cursor":first["next"]}),
        )
        .unwrap();
    assert_eq!(second["runs"][0]["id"], 1);
    assert_eq!(second["runs"][0]["failure_class"], "model");
    assert!(second.get("next").is_none());
    let filtered = replica
        .read(
            "dreamer.runs",
            &json!({"project":PROJECT,"task":"swe:compress-cues"}),
        )
        .unwrap();
    assert_eq!(filtered["runs"].as_array().unwrap().len(), 1);
    assert_eq!(
        replica
            .read("dreamer.runs", &json!({"project":EMPTY}))
            .unwrap()["runs"],
        json!([])
    );
    assert_eq!(
        replica
            .read(
                "dreamer.runs",
                &json!({"project":PROJECT,"task":"swe:compress-cues","cursor":first["next"]})
            )
            .unwrap_err()
            .code,
        "bad_cursor"
    );
}

#[test]
fn a_runs_changes_count_merges_and_archives_and_every_failed_run_has_a_class() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    let decision = json!({"writer":"dreamer:curate","rows":[
        {"memoryId":5,"before":{"status":"active","supersededByMemoryId":null},"after":{"status":"archived","supersededByMemoryId":6}},
        {"memoryId":6,"before":{"status":"active","content":"a"},"after":{"status":"active","content":"b"}},
        {"memoryId":8,"before":{"status":"active"},"after":{"status":"archived"}},
        {"memoryId":9,"before":null,"after":{"status":"active"}},
        {"memoryId":10,"before":{"status":"active"},"after":{"status":"active"}}
    ]});
    conn.execute_batch(&format!(
        "INSERT INTO dream_task_runs (id, task, kind, level, owner_id, profile, started_at, ended_at, outcome, error)
           VALUES (5, 'swe:curate', 'curate', 'project', '{PROJECT}', 'memory-swe', 1700020000000, 1700020001000, 'lock_lost', 'the project''s lock passed to another writer'),
                  (6, 'swe:curate', 'curate', 'project', '{PROJECT}', 'memory-swe', 1700030000000, 1700030001000, 'interrupted', NULL),
                  (50, 'swe:curate', 'curate', 'project', '{PROJECT}', 'memory-swe', 1, 2, 'applied', NULL);
         INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at, before_json)
           VALUES ('{PROJECT}', 'dream-run:5:curate:0', 'curate', '{{}}', 1, '{decision}'),
                  ('{PROJECT}', 'dream-run:50:curate:0', 'curate', '{{}}', 1, '{decision}');"
    ))
    .unwrap();
    let mut replica = fixture.replica();
    let runs = replica
        .read(
            "dreamer.runs",
            &json!({"project":PROJECT,"task":"swe:curate"}),
        )
        .unwrap();
    assert_eq!(runs["runs"][0]["failure_class"], "interrupted");
    assert_eq!(runs["runs"][1]["failure_class"], "lock_lost");
    assert_eq!(
        runs["runs"][1]["changes"],
        json!({"written": 2, "merged": 1, "archived": 1})
    );
    // Run 5's key range doesn't reach run 50's rows.
    let run = replica.read("dreamer.run", &json!({"id":5})).unwrap();
    assert_eq!(run["run"]["changed_memory_ids"], json!([5, 6, 8, 9]));
}

#[test]
fn one_run_shows_its_batches_dropped_proposals_and_changed_memories() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let run = replica.read("dreamer.run", &json!({"id":2})).unwrap()["run"].clone();
    assert_eq!(run["project"], PROJECT);
    assert_eq!(
        run["batches"],
        json!([
            {"model":"anthropic/claude-haiku-4-5","runner":"thalamus-harness","child_session":"ck-dream-2.0","tokens":{"input":3000,"output":500}},
            {"model":"openai/gpt-5-mini","runner":"thalamus-harness","child_session":"ck-dream-2.1","tokens":{"input":2400,"output":300}}
        ])
    );
    assert_eq!(
        run["dropped"].to_string(),
        concat!(
            r#"[{"memory_id":4,"reason":"memory 4 changed after the batch read it (revision 1, now 2)"},"#,
            r#"{"memory_id":7,"reason":"memory 7: shareable=true is not written; ck-mc has no check for sensitive memory text, so the dreamer never makes a memory shareable"}]"#,
        )
    );
    assert_eq!(run["changed_memory_ids"], json!([3]));
    let running = replica.read("dreamer.run", &json!({"id":3})).unwrap()["run"].clone();
    assert_eq!(
        (
            running["batches"].clone(),
            running["dropped"].clone(),
            running["changed_memory_ids"].clone()
        ),
        (json!([]), json!([]), json!([]))
    );
    assert_eq!(
        replica
            .read("dreamer.run", &json!({"id":99}))
            .unwrap_err()
            .code,
        "run_not_found"
    );
}

#[test]
fn docs_run_detail_exposes_folder_outcomes_separately_from_model_batches() {
    let fixture = Fixture::new();
    let roots = json!([
        {"root": "/projects/one", "outcome": "applied", "error": null},
        {"root": "/projects/two", "outcome": "skipped", "error": "another folder's proposal is waiting"}
    ]);
    let records = json!([
        {"model": "p/m", "input_tokens": 9, "output_tokens": 8}, roots[0], roots[1]
    ]);
    fixture.context().execute(
        "INSERT INTO dream_task_runs (id, task, kind, level, owner_id, profile, started_at, ended_at, outcome, batches_json)
         VALUES (90, 'swe:maintain-docs', 'maintain-docs', 'project', ?1, 'memory-swe', 1, 2, 'applied', ?2)",
        rusqlite::params![PROJECT, records.to_string()],
    ).unwrap();
    let result = fixture
        .replica()
        .read("dreamer.run", &json!({"id":90}))
        .unwrap();
    assert_eq!(result["run"]["root_outcomes"], roots);
    assert_eq!(result["run"]["batches"].as_array().unwrap().len(), 1);
    assert_eq!(result["run"]["batches"][0]["model"], "p/m");
}

pub(crate) fn assert_run_dropped_kinds(
    conn: &Connection,
    task: &str,
    applied: &crate::dreamer::task::Applied,
    kinds: &[Option<&str>],
) {
    use crate::dreamer::store::{finish_run, start_run, OwnerKey, RunEnd};

    let id = start_run(conn, &OwnerKey::project(PROJECT), task, task, "test", T).unwrap();
    finish_run(
        conn,
        id,
        &RunEnd {
            outcome: "applied".into(),
            proposed: applied.proposed,
            applied: applied.applied,
            dropped: applied.dropped.clone(),
            ..RunEnd::default()
        },
        T + 1,
    )
    .unwrap();
    assert_stored_run_dropped_kinds(conn, id, kinds);
}

pub(crate) fn assert_stored_run_dropped_kinds(conn: &Connection, id: i64, kinds: &[Option<&str>]) {
    let stored: String = conn
        .query_row(
            "SELECT dropped_json FROM dream_task_runs WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    let stored: Vec<Value> = serde_json::from_str(&stored).unwrap();
    let mut replica = super::tests::replica(None);
    replica.context = Some(
        Connection::open_with_flags(conn.path().unwrap(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap(),
    );
    let run = replica.read("dreamer.run", &json!({"id": id})).unwrap();
    let read = run["run"]["dropped"].as_array().unwrap();
    assert_eq!(stored.len(), kinds.len());
    assert_eq!(read.len(), kinds.len());
    for ((stored, read), kind) in stored.iter().zip(read).zip(kinds) {
        if let Some(kind) = kind {
            assert_eq!(stored["kind"], *kind);
            assert_eq!(read["kind"], *kind);
            assert_eq!(read["reason"], stored["text"]);
            assert!(!read["summary"].as_str().unwrap().is_empty());
        } else {
            assert!(stored.is_string());
            assert_eq!(&read["reason"], stored);
            assert!(read.get("kind").is_none());
            assert!(read.get("summary").is_none());
        }
    }
}

pub(super) fn seed_action_run(conn: &Connection) -> i64 {
    let id = 5;
    conn.execute(
        "INSERT INTO dream_task_runs (id, task, kind, level, owner_id, profile, started_at, ended_at, outcome, proposed, applied)
           VALUES (?1, 'swe:curate', 'curate', 'project', ?2, 'memory-swe', 1700020000000, 1700020001000, 'applied', 6, 6)",
        params![id, PROJECT],
    ).unwrap();
    // In the order a run writes them, which the first before and the last
    // after follow.
    for (decision, rows) in [
        (
            0,
            json!([
                {"memoryId":8,"before":{"status":"active"},"after":{"status":"archived"}},
                {"memoryId":5,"before":{"status":"active","supersededByMemoryId":null},"after":{"status":"archived","supersededByMemoryId":7}},
                {"memoryId":6,"before":{"status":"active","content":"old"},"after":{"status":"active","content":"new"}},
                {"memoryId":9,"before":null,"after":{"status":"active","content":"first draft"}}
            ]),
        ),
        (
            1,
            json!([
                {"memoryId":5,"before":{"status":"archived","supersededByMemoryId":7},"after":{"status":"archived","supersededByMemoryId":6}},
                {"memoryId":9,"before":{"status":"active","content":"first draft"},"after":{"status":"active","content":"refined"}}
            ]),
        ),
    ] {
        insert_action_decision(conn, id, decision, rows);
    }
    id
}

fn insert_action_decision(conn: &Connection, run: i64, decision: i64, rows: Value) {
    conn.execute(
        "INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at, before_json)
           VALUES (?1, ?2, 'curate', '{}', 1700020000000, ?3)",
        params![PROJECT, format!("dream-run:{run}:curate:{decision}"), json!({"writer":"dreamer:curate","rows":rows}).to_string()],
    ).unwrap();
}

fn action_run() -> Value {
    let fixture = Fixture::new();
    let id = seed_action_run(&fixture.context());
    fixture
        .replica()
        .read("dreamer.run", &json!({"id":id}))
        .unwrap()["run"]
        .clone()
}

#[test]
fn dreamer_run_reports_a_merge_into_the_last_target() {
    let run = action_run();
    assert_eq!(
        run["changed_memories"][0],
        json!({"id":5,"action":"merged","into":6})
    );
}

#[test]
fn dreamer_run_reports_a_rewrite() {
    let run = action_run();
    assert_eq!(
        run["changed_memories"][1],
        json!({"id":6,"action":"rewritten"})
    );
}

#[test]
fn dreamer_run_reports_an_archive() {
    let run = action_run();
    assert_eq!(
        run["changed_memories"][2],
        json!({"id":8,"action":"archived"})
    );
}

#[test]
fn dreamer_run_reports_an_add_then_rewrite_as_one_add_without_changing_counts() {
    let run = action_run();
    let rows = run["changed_memories"].as_array().unwrap();
    assert_eq!(
        json!(rows.iter().map(|row| row["id"].clone()).collect::<Vec<_>>()),
        run["changed_memory_ids"]
    );
    assert_eq!(run["changed_memory_ids"], json!([5, 6, 8, 9]));
    assert_eq!(run["changes"], json!({"merged":1,"archived":1,"written":4}));
    assert_eq!(rows[3], json!({"id":9,"action":"added"}));
}

#[test]
fn dreamer_run_keeps_the_id_when_the_final_snapshot_cannot_name_an_action() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    let id = seed_action_run(&conn);
    insert_action_decision(
        &conn,
        id,
        2,
        json!([
            {"memoryId":6,"before":{"status":"active","content":"new"},"after":null}
        ]),
    );
    let result = fixture
        .replica()
        .read("dreamer.run", &json!({"id":id}))
        .unwrap();
    assert_eq!(result["run"]["changed_memories"][1], json!({"id":6}));
}

/// A run's tenth decision about a memory comes after its second, though its
/// key sorts first as text.
#[test]
fn dreamer_run_takes_the_last_of_more_than_ten_decisions_as_the_final_state() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    conn.execute(
        "INSERT INTO dream_task_runs (id, task, kind, level, owner_id, profile, started_at, ended_at, outcome, proposed, applied)
           VALUES (61, 'swe:curate', 'curate', 'project', ?1, 'memory-swe', 1700020000000, 1700020001000, 'applied', 2, 2)",
        params![PROJECT],
    )
    .unwrap();
    for (decision, before, after) in [
        (
            2,
            json!({"status":"active","content":"long"}),
            json!({"status":"active","content":"short"}),
        ),
        (
            10,
            json!({"status":"active","content":"short"}),
            json!({"status":"archived","content":"short"}),
        ),
    ] {
        insert_action_decision(
            &conn,
            61,
            decision,
            json!([{"memoryId":5,"before":before,"after":after}]),
        );
    }
    let run = fixture
        .replica()
        .read("dreamer.run", &json!({"id":61}))
        .unwrap()["run"]
        .clone();
    assert_eq!(
        run["changed_memories"],
        json!([{"id":5,"action":"archived"}])
    );
}
