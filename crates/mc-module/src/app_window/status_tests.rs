use super::*;
use crate::app_read::{tests as fixture, Breakdown};
use rusqlite::{Connection, OpenFlags};
use std::time::Instant;

#[test]
fn chat_status_usage_distinguishes_provider_estimate_and_no_reading() {
    let mut replica = fixture::replica(None);
    let key = fixture::key();
    for (source, tokens, last_response, last_input, expected) in [
        (
            "provider",
            7_000,
            json!(123),
            json!(7_000),
            json!({
                "tokens":7_000, "source":"provider", "window":10_000, "threshold":8_000
            }),
        ),
        (
            "estimate",
            6_000,
            json!(124),
            Value::Null,
            json!({
                "tokens":6_000, "source":"estimate", "window":10_000, "threshold":8_000
            }),
        ),
        ("estimate", 6_000, Value::Null, Value::Null, Value::Null),
    ] {
        let snapshot = replica.snapshots.get_mut(&key).unwrap();
        snapshot.meta["last_response_time_ms"] = last_response;
        snapshot.meta["last_input_tokens"] = last_input;
        snapshot.meta["execute_threshold"] = json!({"tokens":8_000});
        snapshot.breakdown = Breakdown::from_value(json!({
            "total":{"tokens":tokens,"source":source}, "context_window":{"tokens":10_000}
        }));
        assert_eq!(
            replica.chat_status(&key).unwrap()["usage"],
            expected,
            "{source}"
        );
    }
}

#[test]
fn chat_status_waits_and_nightly_failures_do_not_forward_diagnostics() {
    let (waiting, problems) = summary_wait(&json!({"state":"waiting", "on":"capacity", "cause":{
        "code":"no_model", "message":"recorded provider diagnostic /private/path"
    }}));
    assert_eq!(
        waiting,
        json!({"code":"no_model", "text":"No model is available for summaries."})
    );
    assert_eq!(problems[0]["code"], "summaries_waiting");
    for (code, text) in [
        ("cost_unknown", "No model is chosen for summaries."),
        (
            "not_runnable",
            "The model chosen for summaries can't be used in this app.",
        ),
        (
            "tried_out",
            "No model could write the last summary. Magic Context tries again by itself.",
        ),
    ] {
        let (waiting, problems) = summary_wait(&json!({"state":"waiting", "on":"capacity",
            "until_ms":5, "cause":{"code":code, "message":"account at /private/path"}}));
        assert_eq!(waiting, json!({"code":code, "text":text}));
        assert_eq!(problems[0]["code"], "summaries_waiting", "{code}");
    }
    let offline = json!({"state":"waiting", "on":"capacity", "cause":{"code":"offline"}});
    assert_eq!(summary_wait(&offline).0["code"], "capacity");
    assert!(summary_wait(&offline).1.is_empty());
    let projected = nightly(&json!({"enabled":true,"included":true,
        "lock":{"task":"swe:keeper", "run_id":1},
        "tasks":[{"task":"swe:keeper","kind":"keeper","enabled":true,"next_due_at":55},
                 {"task":"swe:curate","kind":"curate","enabled":true,"last":{"status":"waiting","at":44,"error":"cost_unknown: private path"}},
                 {"task":"swe:verify","kind":"verify","enabled":true,"last":{"status":"waiting","at":43,"error":"tried_out: private path"}}]
    }));
    assert_eq!(
        projected,
        json!({"on":true,"next_run_ms":55,"last_run_ms":44,
            "running":{"task":"keeper","done":null,"total":null},"failing":[{
                "task":"curate","code":"cost_unknown","text":"No model is chosen for nightly work."
            },{
                "task":"verify","code":"tried_out",
                "text":"No model could do this nightly task. It tries again the next night."
            }]
        })
    );
}

#[test]
fn chat_status_matches_desktop_counts_without_returning_private_fields() {
    let (dir, path, read) = fixture::summary_db(1);
    let write = crate::context_db::ContextDb::open(&path).unwrap();
    write.with_connection(|conn| conn.execute_batch(
        "INSERT INTO notes (type,status,content,harness,session_id,project_path,created_at,updated_at)
              VALUES ('session','active','private note','opencode2','s','private/project',1,1),
                     ('session','dismissed','dismissed note','opencode2','s','private/project',1,1),
                     ('session','active','another chat','opencode2','other','private/project',1,1);
         INSERT INTO memories(level, owner_id, category, origin_category, content,
             normalized_hash, status, importance, source_type, first_seen_at, created_at, updated_at, last_seen_at)
              VALUES ('project','private/project','swe:constraints','CONSTRAINTS',
                   'private memory','fixture','active',50,'agent',1,1,1,1);",
    )).unwrap();
    let mut replica = fixture::replica(Some(read));
    let key = fixture::key();
    replica.apps.add(key.clone(), "private/project");
    replica
        .apps
        .presets
        .insert(key.clone(), Some("head".into()));
    let meta = &mut replica.snapshots.get_mut(&key).unwrap().meta;
    meta["queued_stamp_count"] = json!(2);
    meta["memory_block_count"] = json!(7);
    meta["historian_last_error"] = json!("private diagnostic");
    replica.snapshots.get_mut(&key).unwrap().window = Some(Counts {
        queued_tokens: 23,
        through_message: Some(1),
    });
    let status = replica.chat_status(&key).unwrap();
    let row = |replica: &mut Replica, section| {
        replica
            .read(
                "session_data.read",
                &fixture::request(json!({"section":section})),
            )
            .unwrap()["row"]
            .clone()
    };
    let meta = row(&mut replica, "meta");
    let breakdown = row(&mut replica, "token_breakdown");
    let summary = row(&mut replica, "summarizer");
    let memories = replica
        .read(
            "memories.stats",
            &json!({"level":"project","owner":"private/project"}),
        )
        .unwrap();
    let sessions = replica
        .read("sessions.page", &json!({"project":"private/project"}))
        .unwrap();
    assert_eq!(
        status["queue"],
        json!({"parts":meta["queued_stamp_count"], "tokens":23})
    );
    assert_eq!(status["summaries"]["count"], meta["compartment_count"]);
    assert_eq!(
        status["summaries"]["running"],
        summary["summarizer"]["state"] == "running"
    );
    assert_eq!(status["usage"]["tokens"], breakdown["total"]["tokens"]);
    assert_eq!(
        status["usage"]["window"],
        breakdown["context_window"]["tokens"]
    );
    assert_eq!(
        status["parts"],
        json!([{"item":"conversation", "tokens":breakdown["parts"][0]["tokens"]}])
    );
    assert_eq!(
        status["memories"],
        json!({"in_prompt":meta["memory_block_count"], "stored":memories["total"]})
    );
    assert_eq!(status["notes"]["open"], 1);
    assert_eq!(
        status["notes"]["open"],
        sessions["sessions"][0]["note_count"]
    );
    assert!(meta.get("_app_window").is_none());
    assert!(!status.to_string().contains("private"));

    let path = dir.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    store
        .save_app_snapshot(replica.snapshots.get(&key).unwrap())
        .unwrap();
    replica.snapshots.clear();
    replica.store =
        Some(Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap());
    assert_eq!(replica.chat_status(&key).unwrap()["queue"], status["queue"]);
}

#[test]
fn chat_status_is_read_only_and_never_loads_the_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let (_summary_dir, summary_path, summary_read) = fixture::summary_db(1);
    let summary_db = crate::context_db::ContextDb::open(&summary_path).unwrap();
    summary_db
        .with_connection(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<2000)
         INSERT INTO compartments (session_id, sequence, start_message, end_message,
              start_message_id, end_message_id, title, content, importance, created_at, harness)
         SELECT 's',i,i,i,'m'||i,'m'||i,'Earlier work','A summary',50,i,'opencode2' FROM n;",
            )
        })
        .unwrap();
    let path = dir.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let mut snap = fixture::fixture();
    snap.newest = 100_000;
    snap.meta["compartment_count"] = json!(2_000);
    snap.breakdown = Breakdown::from_value(json!({
        "total":{"tokens":71000,"source":"provider"}, "context_window":{"tokens":200000},
        "parts":[{"part":"history_raw", "tokens":71000}],
        "items":(1..=2000).map(|id| json!({"item":"summary", "id":id, "tokens":21})).collect::<Vec<_>>(),
    }));
    store.save_app_snapshot(&snap).unwrap();
    let conn = Connection::open(path).unwrap();
    // An undecodable row makes this fail if status falls back to the full
    // desktop checkpoint loader rather than reading only its header.
    conn.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(4) UNION ALL SELECT i+1 FROM n WHERE i<100000)
         INSERT INTO app_read_messages
         SELECT 'thalamus-harness','opencode2','s','m'||i,i,i,
                CASE WHEN i=100000 THEN X'FF' ELSE (SELECT row FROM app_read_messages WHERE message_id='m1') END
           FROM n;",
    )
    .unwrap();
    let mut replica = fixture::replica(Some(summary_read));
    replica.snapshots.clear();
    replica.apps.add(snap.key.clone(), "pj-perf");
    let version = || {
        conn.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let file_time = std::fs::metadata(&store.path).unwrap().modified().unwrap();
    replica.store =
        Some(Connection::open_with_flags(&store.path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap());
    let start = Instant::now();
    let cold = replica.chat_status(&snap.key).unwrap();
    let cold_us = start.elapsed().as_micros();
    assert_eq!(cold["summaries"]["count"], 2000);
    assert_eq!(cold["summaries"]["through_message"], 2_000);
    assert_eq!(cold["summaries"]["newest_message"], 100_000);
    assert!(cold["queue"]["tokens"].is_null());
    let message = snap.messages["m1"].clone();
    snap.messages
        .extend((4..=100_000).map(|id| (format!("m{id}"), message.clone())));
    let key = snap.key.clone();
    snap.window = Some(Counts {
        through_message: Some(2_000),
        queued_tokens: 0,
    });
    replica.snapshots.insert(key.clone(), snap);
    let mut times: Vec<_> = (0..100)
        .map(|_| {
            let start = Instant::now();
            let warm = replica.chat_status(&key).unwrap();
            let us = start.elapsed().as_micros();
            assert_eq!(warm["summaries"], cold["summaries"]);
            us
        })
        .collect();
    times.sort_unstable();
    println!("CHAT_STATUS messages=100000 summaries=2000 cold_us={cold_us} warm_p95_us={} warm_max_us={}", times[94], times[99]);
    assert!(times[94] < 50_000, "warm chat status exceeded 50 ms");
    assert_eq!(version(), before);
    assert_eq!(
        std::fs::metadata(&store.path).unwrap().modified().unwrap(),
        file_time
    );
}
