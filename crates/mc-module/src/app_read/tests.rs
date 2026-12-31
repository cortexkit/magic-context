use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};
use futures_util::FutureExt;
use std::collections::BTreeSet;

pub(super) fn key() -> SessionRef {
    SessionRef::new("thalamus-harness", "opencode2", "s")
}
pub(super) fn fixture() -> Snapshot {
    let mut messages = BTreeMap::new();
    for (i, state) in [(1, "raw"), (2, "raw"), (3, "dropped")] {
        let mid = format!("m{i}");
        messages.insert(mid.clone(), Arc::new(Message { ordinal:i, at_ms:i*10, row:json!({"message_id":mid,"state":state,"compartment_id":null,"outside_reason":null,"split":null,"stamped_parts":[],"dropped_parts":[],"parts":{"tagged":1,"stamped":0,"dropped":0}}).into() }));
    }
    Snapshot {
        key: key(),
        base: 1,
        newest: 3,
        ready: true,
        meta: json!({"compartment_count":1,"newest_compartment_at_ms":40,"queued_stamp_count":0,"compartment_in_progress":false,"historian_failure_count":0,"historian_last_error":null,"memory_block_count":0,"cache_ttl":null,"last_response_time_ms":30}),
        breakdown: Breakdown::from_value(
            json!({"managed":{"value":true},"as_of":{"step_ref":"m3","at_ms":30},"total":{"tokens":80,"source":"provider"},"context_window":{"tokens":100000,"source":"usage"},"parts":[{"part":"history_raw","tokens":10,"estimate":true,"count":2}],"unattributed":70,"estimation_source":"legacy_estimate"}),
        ),
        window: None,
        compartments: vec![summaries::Summary {
            sequence: 1,
            first_message_id: "m1".into(),
            last_message_id: "m1".into(),
            first_message_ordinal: 1,
            last_message_ordinal: 1,
        }],
        messages,
        decisions: vec![],
    }
}

/// Store the fixture's one summary for `session` in `context.db`, covering
/// its messages from `m1` to `m{last}`. It is the summary the sample session
/// ([`crate::session::Session::app_sample_snapshot`]) holds when `last` is 1.
pub(super) fn insert_summary(conn: &Connection, session: &str, last: u64) {
    conn.execute(
        "INSERT INTO compartments (session_id, sequence, start_message, end_message,
             start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance,
             created_at, harness)
         VALUES (?1, 1, 1, ?2, 'm1', ?3, 'Earlier work', 'A summary', 'detail', 'short',
             'tiny', 'cue', 70, 40, 'opencode2')",
        params![
            session,
            i64::try_from(last).expect("fixture ordinal fits SQLite INTEGER"),
            format!("m{last}")
        ],
    )
    .unwrap();
}

/// A `context.db` holding only the fixture session's summary
/// ([`insert_summary`]): its directory, its path, and a read-only
/// connection like the replica's.
pub(super) fn summary_db(last: u64) -> (tempfile::TempDir, std::path::PathBuf, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    db.with_connection(|conn| {
        insert_summary(conn, "s", last);
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    (dir, path, conn)
}

pub(super) fn replica(context: Option<Connection>) -> Replica {
    replica_of(fixture(), context)
}

fn replica_of(s: Snapshot, context: Option<Connection>) -> Replica {
    Replica {
        cache: Default::default(),
        summaries_unread: Default::default(),
        known: HashSet::new(),
        load_failed: false,
        snapshots: HashMap::from([(s.key.clone(), s)]),
        store: None,
        context,
        sharing: Arc::default(),
        packs: Arc::default(),
        message_index: None,
        message_coverage: Default::default(),
        watches: watch::Hub::new(),
        summarizers: Default::default(),
        heads: HashMap::new(),
        idle_heads: Default::default(),
        head_warnings: Default::default(),
        apps: Default::default(),
        stores: Default::default(),
    }
}
pub(super) fn request(extra: Value) -> Value {
    let mut p = extra;
    p["session"] = json!(key());
    p
}

pub(super) fn save_fixture(
    store: &crate::store::Store,
    snapshot: &Snapshot,
    reverted: Option<u64>,
) {
    let rows: Vec<_> = snapshot
        .messages
        .iter()
        .map(|(mid, m)| IndexRow {
            mid: mid.clone(),
            ordinal: m.ordinal,
            at_ms: m.at_ms,
        })
        .collect();
    store
        .save_app_index(&snapshot.key, &rows, reverted)
        .unwrap();
    store.save_app_snapshot(snapshot).unwrap();
}

#[test]
fn session_data_versions_both_sections_and_preserves_required_fields() {
    let mut replica = replica(None);
    for section in ["meta", "token_breakdown"] {
        let mut p = request(json!({"section":section}));
        let first = replica.read("session_data.read", &p).unwrap();
        assert_eq!(first["state"], "ready");
        assert!(first["version"].as_str().unwrap().starts_with("mca1:"));
        p["if_version"] = first["version"].clone();
        let next = replica.read("session_data.read", &p).unwrap();
        assert_eq!(next["state"], "unchanged");
        assert!(next.get("row").is_none());
    }
    let row = replica
        .read(
            "session_data.read",
            &request(json!({"section":"token_breakdown"})),
        )
        .unwrap()["row"]
        .clone();
    assert_eq!(row["managed"]["value"], true);
    assert_eq!(row["parts"][0]["estimate"], true);
    assert_eq!(row["total"]["source"], "provider");
    assert_eq!(
        replica
            .read(
                "session_data.read",
                &request(json!({"section":"execute_threshold"}))
            )
            .unwrap_err()
            .code,
        "app_op_unavailable"
    );
}

#[test]
fn historian_failure_fields_round_trip_and_legacy_saved_state_keeps_its_history() {
    use crate::{
        session::Session,
        store::{Durable, Store},
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = Store::open(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    let session = key();
    let mut old = serde_json::to_value(Durable::default()).unwrap();
    old["app"] = json!({
        "last_model":"provider/model", "failures":3, "last_error":"summary timed out",
        "stamps":[[["m2","p"],123]]
    });
    conn.execute(
        "INSERT INTO sessions (runner, harness, session, state) VALUES (?1, ?2, ?3, ?4)",
        params![
            session.runner,
            session.harness,
            session.session,
            old.to_string()
        ],
    )
    .unwrap();

    let mut state = store
        .load(&session)
        .expect("the saved session predates failure times");
    let mut restored = Session::app_sample_session();
    restored.restore(state.clone());
    let meta = restored.app_snapshot().meta;
    assert_eq!(meta["historian_failure_count"], 3);
    assert_eq!(meta["historian_last_error"], "summary timed out");
    assert_eq!(meta.get("historian_last_error_at_ms"), Some(&Value::Null));
    assert_eq!(meta["historian_failures_since_success"], 0);

    state.app.last_error_at_ms = Some(1_699_999_950_000);
    state.app.failures_since_success = 2;
    store.save(&session, &state).unwrap();
    let app = store.load(&session).unwrap().app;
    assert_eq!(app, state.app);

    // The pre-upgrade JSON reader uses this shape, including the stamp codec.
    #[derive(Deserialize)]
    struct LegacySessionState {
        last_model: Option<String>,
        failures: u64,
        last_error: Option<String>,
        #[serde(with = "stamp_map")]
        stamps: BTreeMap<(String, String), u64>,
    }
    let legacy: LegacySessionState =
        serde_json::from_value(serde_json::to_value(&app).unwrap()).unwrap();
    assert_eq!(legacy.last_model, app.last_model);
    assert_eq!(legacy.failures, app.failures);
    assert_eq!(legacy.last_error, app.last_error);
    assert_eq!(legacy.stamps, app.stamps);
}

#[tokio::test]
async fn historian_failure_defaults_apply_to_a_legacy_meta_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let mut snapshot = fixture();
    snapshot.meta["historian_failure_count"] = json!(3);
    snapshot.meta["historian_last_error"] = json!("summary timed out");
    save_fixture(&store, &snapshot, None);

    let reader = AppRead::new(Some(store.path.clone()), None);
    let reply = reader
        .read("session_data.read", request(json!({"section":"meta"})))
        .await
        .unwrap();
    let meta = &reply["row"];
    assert_eq!(meta["historian_failure_count"], 3);
    assert_eq!(meta["historian_last_error"], "summary timed out");
    assert_eq!(meta.get("historian_last_error_at_ms"), Some(&Value::Null));
    assert_eq!(meta["historian_failures_since_success"], 0);
}

#[test]
fn states_distinguishes_raw_dropped_summarized_and_outside_and_is_conditional() {
    let mut replica = replica(None);
    let mut p = request(json!({"message_ids":["m1","m2","m3","absent"]}));
    let value = replica.read("context.states", &p).unwrap();
    assert_eq!(value["state"], "ready");
    let states: Vec<_> = value["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["summarized", "raw", "dropped", "outside"]);
    assert_eq!(value["messages"][0]["compartment_id"], "1");
    let raw = replica
        .read("context.states", &request(json!({"message_ids":["m2"]})))
        .unwrap();
    assert_eq!(raw["compartments"], json!([]));
    assert!(value["messages"][0]["split"].is_null());
    p["if_version"] = value["version"].clone();
    assert_eq!(
        replica.read("context.states", &p).unwrap()["state"],
        "unchanged"
    );
    for ids in [
        json!([]),
        json!(["m1", "m1"]),
        json!((0..101).map(|i| i.to_string()).collect::<Vec<_>>()),
    ] {
        assert_eq!(
            replica
                .read("context.states", &request(json!({"message_ids":ids})))
                .unwrap_err()
                .code,
            "invalid_params"
        );
    }
}

/// A switch to another harness can leave two summaries on the same messages.
#[test]
fn states_list_every_summary_that_covers_a_message() {
    let summary = |sequence: i64, start: i64, end: i64| summaries::Summary {
        sequence,
        first_message_id: format!("m{start}").into(),
        last_message_id: format!("m{end}").into(),
        first_message_ordinal: start,
        last_message_ordinal: end,
    };
    for (ranges, asked) in [([(1, 1), (1, 1)], "m1"), ([(1, 2), (1, 2)], "m2")] {
        let mut snapshot = fixture();
        snapshot.compartments = ranges
            .iter()
            .zip(1..)
            .map(|(&(start, end), sequence)| summary(sequence, start, end))
            .chain([summary(3, 3, 3)])
            .collect();
        let mut replica = replica_of(snapshot, None);
        let value = replica
            .read("context.states", &request(json!({"message_ids":[asked]})))
            .unwrap();
        assert_eq!(value["messages"][0]["compartment_id"], "1");
        let listed: Vec<_> = value["compartments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|summary| summary["compartment_id"].as_str().unwrap())
            .collect();
        assert_eq!(listed, ["1", "2"], "{ranges:?}");
    }
}

#[test]
fn compartment_returns_stored_tiers_and_boundaries() {
    let (_dir, _, conn) = summary_db(1);
    let mut replica = replica(Some(conn));
    let value = replica
        .read(
            "context.compartment",
            &request(json!({"compartment_id":"1"})),
        )
        .unwrap();
    assert_eq!(value["compartment"]["summary_markdown"], "A summary");
    assert_eq!(value["compartment"]["tiers"]["p4"], "cue");
    assert_eq!(value["compartment"]["first_message_id"], "m1");
    assert_eq!(
        replica
            .read(
                "context.compartment",
                &request(json!({"compartment_id":"2"}))
            )
            .unwrap_err()
            .code,
        "compartment_not_found"
    );
}

#[test]
fn cache_why_refuses_to_invent_a_producer_join_and_bounds_producers() {
    let mut replica = replica(None);
    let value = replica
        .read(
            "context.cache_why",
            &request(json!({"producers":[{"producer_ref":"step-1","at_ms":10}]})),
        )
        .unwrap();
    assert_eq!(value["join"], "unavailable");
    assert_eq!(value["join_reason"], "runner_step_identity_not_recorded");
    assert_eq!(value["decisions"], json!([]));
    assert!(value.get("session_kind").is_none());
    assert!(value.get("cause_detail").is_none());
    let too_many: Vec<_> = (0..101)
        .map(|n| json!({"producer_ref":n.to_string()}))
        .collect();
    assert_eq!(
        replica
            .read("context.cache_why", &request(json!({"producers":too_many})))
            .unwrap_err()
            .code,
        "invalid_params"
    );
}

#[test]
fn lookup_uses_the_recorded_runner_and_fails_closed_on_ambiguity() {
    let mut replica = replica(None);
    let wrong = SessionRef::new("opencode2", "opencode2", "s");
    let refusal = replica.locate(&wrong).unwrap_err();
    assert_eq!(refusal.code, "session_runner_mismatch");
    assert_eq!(refusal.detail.unwrap()["runner"], "thalamus-harness");
    assert_eq!(
        replica
            .locate(&SessionRef::new("runner", "opencode2", "absent"))
            .unwrap_err()
            .code,
        "session_not_found"
    );
    let mut duplicate = fixture();
    duplicate.key.runner = "second-runner".into();
    replica.snapshots.insert(duplicate.key.clone(), duplicate);
    assert_eq!(
        replica.locate(&key()).unwrap_err().code,
        "session_ambiguous"
    );
    for method in [
        "project_memory.read",
        "dreamer.read",
        "store.health",
        "config.read",
        "config.embedding_probe",
        "no_such_method",
    ] {
        assert_eq!(
            replica.read(method, &json!({})).unwrap_err().code,
            "app_op_unavailable"
        );
    }
}

fn search_db() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let entries: Vec<_> = (1..=55)
        .map(|i| {
            Entry::new(
                i,
                format!("m{i}"),
                Role::Assistant,
                i * 10,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: format!("été 🦀 needle {i}").into(),
                    },
                )],
            )
        })
        .collect();
    db.with_connection(|conn| {
        crate::search::messages::index(conn, "opencode2", "s", &entries)?;
        insert_summary(conn, "s", 1);
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
    let conn = Connection::open_with_flags(
        dir.path().join("context.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    (dir, conn)
}

#[test]
fn search_screened_and_fallback_pages_have_identical_bytes() {
    static SCREENED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    use std::sync::atomic::Ordering::Relaxed;
    let (dir, mut conn) = search_db();
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(_, sql) = event {
                if sql.contains("+message_history_fts.rowid IN") && sql.contains(" MATCH ") {
                    SCREENED.fetch_add(1, Relaxed);
                }
            }
        }),
    )
    .unwrap();
    let mut reader = replica(Some(conn));
    let pages = |reader: &mut Replica| {
        let mut p =
            json!({"query":"needle nomatch","scope":{"session":key()},"sources":["message"]});
        let mut first = reader.read("context.search", &p).unwrap();
        assert_eq!(first["hits"].as_array().unwrap().len(), 50);
        p["cursor"] = first["next_cursor"].clone();
        let mut second = reader.read("context.search", &p).unwrap();
        assert_eq!(second["hits"].as_array().unwrap().len(), 5);
        // The envelope stamps the wall clock on every reply, not the page.
        first["as_of_ms"] = Value::Null;
        second["as_of_ms"] = Value::Null;
        serde_json::to_vec(&[first, second]).unwrap()
    };
    let screened = pages(&mut reader);
    assert!(
        SCREENED.load(Relaxed) > 0,
        "the mapped session must use the rowid screen"
    );

    // Exceed the coverage scan's limit on unmapped rows to force an
    // unscreened read without changing what matches in the test session.
    crate::sqlite_checkpoint::open_context(&dir.path().join("context.db"), Default::default())
        .unwrap()
        .execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10001)
         INSERT INTO message_history_fts(session_id, message_ordinal, message_id, role, content)
         SELECT 'other', i, i, 'user', 'été 🦀 needle ' || i FROM n",
            [],
        )
        .unwrap();
    SCREENED.store(0, Relaxed);
    assert_eq!(pages(&mut reader), screened);
    assert_eq!(
        SCREENED.load(Relaxed),
        0,
        "an incomplete proof must fall back"
    );
}

#[test]
fn search_rechecks_source_ownership_after_forgetting_a_runner() {
    let (dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    let request = json!({"query":"needle","scope":{"session":key()}});
    assert!(!replica.read("context.search", &request).unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());

    replica.forget_session(&key(), ForgetScope::Runner);
    assert!(!replica.snapshots.contains_key(&key()));
    let writer =
        crate::sqlite_checkpoint::open_context(&dir.path().join("context.db"), Default::default())
            .unwrap();
    writer.execute(
        "UPDATE message_history_source SET harness='pi' WHERE session_id='s' AND message_ordinal=1",
        [],
    ).unwrap();
    // The next Setup can repopulate the app projection without an install.
    replica.snapshots.insert(key(), fixture());
    let error = replica.read("context.search", &request).unwrap_err();
    assert_eq!(error.code, "session_ambiguous");
}

#[test]
fn search_reuses_only_clean_source_checks_and_rechecks_after_install() {
    let (dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    let index = Arc::new(crate::search::messages::IndexGeneration::default());
    replica.message_index = Some(Arc::clone(&index));
    let db =
        crate::sqlite_checkpoint::open_context(&dir.path().join("context.db"), Default::default())
            .unwrap();
    db.execute_batch("WITH RECURSIVE n(i) AS (VALUES(56) UNION ALL SELECT i+1 FROM n WHERE i<30000)
      INSERT INTO message_history_source(session_id,message_id,message_ordinal,source_version,normalized_content_hash,role,harness,updated_at)
      SELECT 's','m'||i,i,'d','h','assistant','opencode2',i FROM n;").unwrap();
    let work = crate::sql_work::SqlWork::watch(replica.context.as_mut().unwrap());
    let request = json!({"query":"uniqueabsentword","scope":{"session":key()}});
    let source_scan = "FROM message_history_source WHERE session_id";
    let first = replica.read("context.search", &request).unwrap();
    assert_eq!(first["hits"], json!([]));
    let cold = work.take();
    assert_eq!(cold.running(source_scan), 1);
    let second = replica.read("context.search", &request).unwrap();
    assert_eq!(second["hits"], json!([]));
    let warm = work.take();
    assert_eq!(warm.running(source_scan), 0);
    assert!(
        cold.steps >= warm.steps + 90_000,
        "cold {} steps, warm {}",
        cold.steps,
        warm.steps
    );

    db.execute(
        "UPDATE message_history_index SET harness='pi' WHERE session_id='s'",
        [],
    )
    .unwrap();
    let refused = replica.read("context.search", &request).unwrap_err();
    assert_eq!(refused.code, "session_ambiguous");
    assert_eq!(
        work.take().running(source_scan),
        0,
        "check the owner even when the source check is cached"
    );
    db.execute(
        "UPDATE message_history_index SET harness='opencode2' WHERE session_id='s'",
        [],
    )
    .unwrap();

    index.note_rebuild(&crate::storage_name::StorageId::own("other"));
    assert!(replica.read("context.search", &request).is_ok());
    assert_eq!(
        work.take().running(source_scan),
        0,
        "an unrelated rebuild keeps the check"
    );
    index.note_rebuild(&crate::storage_name::StorageId::own("s"));
    assert!(replica.read("context.search", &request).is_ok());
    assert_eq!(
        work.take().running(source_scan),
        1,
        "recheck the sources after an index rebuild"
    );

    // An install can replace source rows even when the owner record is unchanged.
    db.execute("UPDATE message_history_source SET harness='pi' WHERE session_id='s' AND message_ordinal=30000", []).unwrap();
    replica.installed(key());
    for _ in 0..2 {
        let refusal = replica.read("context.search", &request).unwrap_err();
        assert_eq!(refusal.code, "session_ambiguous");
        assert_eq!(
            work.take().running(source_scan),
            1,
            "a mixed result is not cached"
        );
    }
}

#[test]
fn search_continues_after_the_anchor_when_another_chat_rescores_the_page() {
    let (dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    let mut request = json!({"query":"needle","scope":{"session":key()}});
    let first = replica.read("context.search", &request).unwrap();
    assert_eq!(first["hits"][49]["ordinal"], 50);
    request["cursor"] = first["next_cursor"].clone();

    let mut db =
        crate::sqlite_checkpoint::open_context(&dir.path().join("context.db"), Default::default())
            .unwrap();
    let part = Part::new("p", PartBody::Text { text: "yes".into() });
    let entry = Entry::new(1, "other-1", Role::User, 1, vec![part]);
    crate::search::messages::index(&mut db, "opencode2", "other", &[entry]).unwrap();

    let next = replica.read("context.search", &request).unwrap();
    let ordinals: Vec<_> = next["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["ordinal"].as_i64().unwrap())
        .collect();
    assert_eq!(ordinals, [51, 52, 53, 54, 55]);
    assert!(next["next_cursor"].is_null());
}

#[test]
fn search_continues_from_the_saved_rank_if_the_anchor_is_gone() {
    let (dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    let mut request = json!({"query":"needle","scope":{"session":key()}});
    let first = replica.read("context.search", &request).unwrap();
    assert_eq!(first["hits"][49]["message_id"], "m50");
    request["cursor"] = first["next_cursor"].clone();

    let writer =
        crate::sqlite_checkpoint::open_context(&dir.path().join("context.db"), Default::default())
            .unwrap();
    writer
        .execute(
            "DELETE FROM message_history_fts WHERE session_id='s' AND message_id='m50'",
            [],
        )
        .unwrap();
    let next = replica.read("context.search", &request).unwrap();
    let ids: Vec<_> = next["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["message_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["m51", "m52", "m53", "m54", "m55"]);
    assert!(next["next_cursor"].is_null());
}

#[test]
fn search_reuses_message_index_paginates_and_returns_utf8_byte_ranges() {
    let (_dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    let mut p = json!({"query":"needle","scope":{"session":key()},"sources":["message"]});
    let first = replica.read("context.search", &p).unwrap();
    assert_eq!(first["hits"].as_array().unwrap().len(), 50);
    let hit = &first["hits"][0];
    assert_eq!(hit["at_ms"], 10);
    assert_eq!(hit["session"]["runner"], "thalamus-harness");
    assert_eq!(hit["match_ranges"], json!([[11, 17]]));
    let snippet = hit["snippet"].as_str().unwrap();
    assert_eq!(&snippet[11..17], "needle");
    p["cursor"] = first["next_cursor"].clone();
    let second = replica.read("context.search", &p).unwrap();
    assert_eq!(second["hits"].as_array().unwrap().len(), 5);
    assert!(second["next_cursor"].is_null());
    assert_eq!(search::match_ranges("İ and É", "é"), vec![[7, 9]]);
}

#[test]
fn search_cursor_refuses_old_offset_with_restart_error() {
    let (_dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    let mut p = json!({"query":"needle","scope":{"session":key()}});
    let first = replica.read("context.search", &p).unwrap();
    let (identity, _) = first["next_cursor"]
        .as_str()
        .unwrap()
        .rsplit_once(':')
        .unwrap();

    p["cursor"] = json!(format!("{identity}:50"));
    let refusal = replica.read("context.search", &p).unwrap_err();
    assert_eq!(refusal.code, "cursor_invalid");
    assert_eq!(refusal.message, "Search changed; restart the search.");

    for invalid in [json!(50), json!("50")] {
        p["cursor"] = invalid;
        assert_eq!(
            replica.read("context.search", &p).unwrap_err().code,
            "invalid_params"
        );
    }
}

#[test]
fn search_cursor_resumes_after_tied_hits_when_a_match_is_added_ahead() {
    let (dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    let mut p = json!({"query":"needle","scope":{"session":key()}});
    let first = replica.read("context.search", &p).unwrap();
    for (index, hit) in first["hits"].as_array().unwrap().iter().enumerate() {
        assert_eq!(hit["message_id"], format!("m{}", index + 1));
        assert_eq!(hit["score"], 1.0 / (index + 1) as f64);
    }
    assert_eq!(first["hits"].as_array().unwrap().len(), 50);
    p["cursor"] = first["next_cursor"].clone();

    // The new index row is in history that was already part of this session.
    // Equal document lengths and term frequencies keep the existing scores tied.
    crate::sqlite_checkpoint::open_context(&dir.path().join("context.db"), Default::default())
        .unwrap()
        .execute(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
         VALUES ('s',0,'backfilled','assistant','été 🦀 needle 0')",
            [],
        )
        .unwrap();
    let second = replica.read("context.search", &p).unwrap();
    let ids: Vec<_> = second["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["message_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["m51", "m52", "m53", "m54", "m55"]);
    assert!(second["next_cursor"].is_null());
}

#[test]
fn search_cursor_can_pass_a_hit_that_moved_ahead_of_its_anchor() {
    let (_dir, path, conn) = summary_db(1);
    let writer = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    let insert = |session: &str, ordinal: i64, content: &str| {
        writer.execute(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
             VALUES (?1,?2,?3,'user',?4)",
            params![session, ordinal, format!("m{ordinal}"), content],
        ).unwrap();
    };
    for i in 1..50 {
        insert("s", i, "alpha alpha alpha alpha beta beta beta beta");
    }
    insert("s", 50, "alpha alpha alpha beta x x x x");
    insert("s", 51, "alpha beta beta beta x x x x");
    for i in 1..=70 {
        insert("other", i, "beta beta beta beta x x x x");
    }
    let mut replica = replica(Some(conn));
    let mut p = json!({"query":"alpha beta","scope":{"session":key()}});
    let first = replica.read("context.search", &p).unwrap();
    assert_eq!(first["hits"][49]["message_id"], "m50");

    // Only another session changed. Its new rows make beta the rare term,
    // so m51 moves ahead of m50, after which the cursor continues.
    for i in 71..=270 {
        insert("other", i, "alpha alpha alpha alpha x x x x");
    }
    let restarted = replica.read("context.search", &p).unwrap();
    assert_eq!(restarted["hits"][49]["message_id"], "m51");
    p["cursor"] = first["next_cursor"].clone();
    let second = replica.read("context.search", &p).unwrap();
    assert_eq!(second["hits"], json!([]));
    assert!(second["next_cursor"].is_null());
}

#[tokio::test]
async fn watch_is_work_driven_replays_bounds_quotas_and_reports_lag() {
    let mut replica = replica(None);
    let params = json!({"sessions":[key()]});
    let mut sub = replica.subscribe("direct".into(), &params).unwrap();
    let first = sub.recv().await.unwrap().unwrap();
    assert_eq!(first["kind"], "resync");
    replica.watches.changed(key());
    let notice = sub.recv().await.unwrap().unwrap();
    assert_eq!(notice["sessions"], json!([key()]));
    let mut resumed = replica
        .subscribe(
            "direct".into(),
            &json!({"sessions":[key()],"cursor":first["cursor"]}),
        )
        .unwrap();
    assert_eq!(resumed.recv().await.unwrap().unwrap()["kind"], "changes");
    let mut current = replica
        .subscribe(
            "direct".into(),
            &json!({"sessions":[key()],"cursor":notice["cursor"]}),
        )
        .unwrap();
    assert_eq!(
        current.recv().await.unwrap().unwrap()["sessions"],
        json!([])
    );
    let mut others = Vec::new();
    for _ in 3..8 {
        others.push(replica.subscribe("direct".into(), &params).unwrap());
    }
    assert_eq!(
        replica
            .subscribe("direct".into(), &params)
            .err()
            .unwrap()
            .code,
        "watch_limit_exceeded"
    );
    drop(others);
    for _ in 0..18 {
        replica.watches.changed(key());
    }
    assert_eq!(sub.recv().await.unwrap_err().code, "lagged");
    drop(sub);
    drop(resumed);
    drop(current);
    let mut stale = replica
        .subscribe(
            "direct".into(),
            &json!({"sessions":[key()],"cursor":"unknown:0"}),
        )
        .unwrap();
    assert_eq!(stale.recv().await.unwrap().unwrap()["kind"], "resync");
    assert_eq!(
        replica
            .subscribe("direct".into(), &json!({"sessions":[key(),key()]}))
            .err()
            .unwrap()
            .code,
        "invalid_params"
    );
}

#[tokio::test]
async fn a_watch_follows_sessions_ck_mc_does_not_hold_yet() {
    let mut replica = replica(None);
    let unknown = SessionRef::new("opencode", "opencode", "never-moved");
    let params = json!({"sessions":[key(), {"runner":"opencode","harness":"opencode","session":"never-moved"}]});
    let mut sub = replica.subscribe("direct".into(), &params).unwrap();
    let first = sub.recv().await.unwrap().unwrap();
    assert_eq!(first["kind"], "resync");
    // The known session still updates.
    replica.watches.changed(key());
    assert_eq!(
        sub.recv().await.unwrap().unwrap()["sessions"],
        json!([key()])
    );
    // The other one is named once ck-mc starts holding it.
    replica.watches.changed(unknown.clone());
    assert_eq!(
        sub.recv().await.unwrap().unwrap()["sessions"],
        json!([unknown])
    );
}

#[tokio::test]
async fn published_replica_survives_restart_and_does_not_take_the_session_store_lock() {
    // Hang guard for a test that took <320 ms on Linux (8 s at 25× for Windows Arm).
    let watchdog = std::time::Duration::from_secs(600);
    let dir = tempfile::tempdir().unwrap();
    let store =
        std::sync::Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
    let reader = AppRead::new(Some(store.path.clone()), None);
    save_fixture(&store, &fixture(), None);
    reader.publish(fixture());
    assert_eq!(
        reader
            .read("session_data.read", request(json!({"section":"meta"})))
            .await
            .unwrap()["row"]["compartment_count"],
        1
    );
    // The summary comes from `context.db`, which a restart keeps.
    let (_context, context_path, _) = summary_db(1);
    let reopened = AppRead::new(Some(store.path.clone()), Some(context_path));
    assert_eq!(
        reopened
            .read(
                "context.compartment",
                request(json!({"compartment_id":"1"}))
            )
            .await
            .unwrap()["compartment"]["title"],
        "Earlier work"
    );
    store
        .save(
            &key(),
            &crate::store::Durable {
                queued: BTreeSet::new(),
                ..Default::default()
            },
        )
        .unwrap();
    let (held, locked) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let writer = store.clone();
    let thread = std::thread::spawn(move || {
        writer.with_connection_held(|| {
            let _ = held.send(());
            let _ = released.recv();
        })
    });
    let read = tokio::time::timeout(watchdog, async {
        locked
            .await
            .expect("writer signalled while holding the store lock");
        reader
            .read("session_data.read", request(json!({"section":"meta"})))
            .await
    })
    .await;
    // Release on failure too, so a reader that tried to take the lock can exit.
    drop(release);
    let read = read
        .expect("the replica must answer while the writer still holds the store lock")
        .unwrap();
    thread.join().unwrap();
    assert_eq!(read["row"]["compartment_count"], 1);
}

#[test]
fn samples_v5_remain_pinned() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-app-read-samples-v5");
    let sums = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(sums.as_bytes())),
        "3bfc8103328650fd551e1b2847c195f28e438704f6a1f97db8688a5f4477e536"
    );
    for line in sums.lines() {
        let (hash, name) = line.split_once("  ").unwrap();
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(std::fs::read(root.join(name)).unwrap())
            ),
            hash,
            "changed v5 sample {name}"
        );
    }
}

#[test]
fn samples_v6_remain_pinned() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-app-read-samples-v6");
    let sums = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(sums.as_bytes())),
        "cf68a48f72b966b83fa61cd08f2584d94b836619ec7b2e068d56cca1bd011abf"
    );
    for line in sums.lines() {
        let (hash, name) = line.split_once("  ").unwrap();
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(std::fs::read(root.join(name)).unwrap())
            ),
            hash,
            "changed v6 sample {name}"
        );
    }
}

#[test]
fn samples_v7_remain_pinned() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-app-read-samples-v7");
    let sums = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(sums.as_bytes())),
        "066e35f8267533977f6d26f0b74247356dafb35d67808931b99a37c3394f3b7f"
    );
    for line in sums.lines() {
        let (hash, name) = line.split_once("  ").unwrap();
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(std::fs::read(root.join(name)).unwrap())
            ),
            hash,
            "changed v7 sample {name}"
        );
    }
}

#[test]
fn samples_v8_remain_pinned() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-app-read-samples-v8");
    let sums = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(sums.as_bytes())),
        "ca774971293b9e27bd973e9f4d9a54e856ac179cd6beee60ef8f03c3fa99a68f"
    );
    for line in sums.lines() {
        let (hash, name) = line.split_once("  ").unwrap();
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(std::fs::read(root.join(name)).unwrap())
            ),
            hash,
            "changed v8 sample {name}"
        );
    }
}

#[test]
fn samples_v9_remain_pinned() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-app-read-samples-v9");
    let sums = std::fs::read_to_string(root.join("SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(sums.as_bytes())),
        "b86ea126f60dba44c76295e92026080433ec2d9ec48dd3c08b52414eacde387f"
    );
    for line in sums.lines() {
        let (hash, name) = line.split_once("  ").unwrap();
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(std::fs::read(root.join(name)).unwrap())
            ),
            hash,
            "changed v9 sample {name}"
        );
    }
}

#[tokio::test]
async fn samples_v10() {
    let (_dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    replica.snapshots.clear();
    replica.publish(crate::session::Session::app_sample_snapshot());
    let requests = [
        (
            "meta",
            "session_data.read",
            request(json!({"section":"meta"})),
        ),
        (
            "token-breakdown",
            "session_data.read",
            request(json!({"section":"token_breakdown"})),
        ),
        (
            "states",
            "context.states",
            request(json!({"message_ids":["m1","m2","m3","m4","m5","absent"]})),
        ),
        (
            "compartment",
            "context.compartment",
            request(json!({"compartment_id":"1"})),
        ),
        (
            "cache-why",
            "context.cache_why",
            request(json!({"producers":[{"producer_ref":"runner-step"}]})),
        ),
        (
            "search",
            "context.search",
            json!({"query":"needle", "scope":{"session":key()}, "sources":["message"]}),
        ),
    ];
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let v10 = testdata.join("mc-app-read-samples-v10");
    let mut samples = BTreeMap::new();
    for (name, method, params) in requests {
        let mut response = replica.read(method, &params).unwrap();
        if name == "meta" {
            // v10 pins the row before it carried failure times and streaks.
            let row = response["row"].as_object_mut().unwrap();
            row.remove("historian_last_error_at_ms");
            row.remove("historian_failures_since_success");
            response["version"] = json!(version(&response["row"]));
        }
        if name == "states" {
            without_call_tokens(&mut response);
        }
        if matches!(name, "states" | "cache-why") {
            pin_retired_session_kind(&mut response, &v10.join(format!("{name}.json")));
        }
        if name == "search" {
            let v21 = testdata.join("mc-app-read-samples-v21/search.json");
            let tagged: Value = serde_json::from_slice(&std::fs::read(v21).unwrap()).unwrap();
            with_tagged_stamp(
                &mut response["next_cursor"],
                &tagged["response"]["result"]["next_cursor"],
            );
        }
        response["as_of_ms"] = json!(1700000000000_u64);
        let response: Value = serde_json::from_slice(&result_bytes(response)).unwrap();
        samples.insert(
            format!("{name}.json"),
            json!({"name":name,"request":{"method":method,"params":params},"response":response}),
        );
    }
    let mut sub = replica
        .subscribe("direct".into(), &json!({"sessions":[key()]}))
        .unwrap();
    let mut notice = sub.recv().await.unwrap().unwrap();
    notice["cursor"] = json!("abc:0");
    let response: Value = serde_json::from_slice(&result_bytes(notice)).unwrap();
    samples.insert("watch.json".into(),json!({"name":"watch","request":{"method":"context.watch","params":{"sessions":[key()]}},"response":response}));
    let mut search = None;
    let mut sums = String::new();
    for (name, value) in samples {
        let text = format!("{}\n", serde_json::to_string_pretty(&value).unwrap());
        let frozen = std::fs::read_to_string(v10.join(&name)).unwrap();
        if name == "search.json" {
            // v10 documents offset cursors; only v21 tracks the live search reply.
            search = Some(text.into_bytes());
        } else {
            assert_eq!(frozen, text, "stale v10 sample {name}");
        }
        sums.push_str(&format!(
            "{:x}  {name}\n",
            Sha256::digest(frozen.as_bytes())
        ));
    }
    assert_eq!(
        std::fs::read_to_string(v10.join("SHA256SUMS")).unwrap(),
        sums,
        "stale v10 sample checksums"
    );
    check_samples_v21(&testdata, search.unwrap());
}

/// Give a live `context.search` cursor the stamp it has in a sample under
/// `testdata`. Those sets are published for the apps under a git tag and never
/// change, while what the stamp is made of has: an app only hands it back.
/// The position behind it must still be the same.
pub(super) fn with_tagged_stamp(live: &mut Value, tagged: &Value) {
    let split = |cursor: &Value| -> (String, String) {
        let (stamp, position) = cursor.as_str().unwrap().rsplit_once(':').unwrap();
        (stamp.to_owned(), position.to_owned())
    };
    let ((stamp, position), (_, tagged_position)) = (split(live), split(tagged));
    assert!(stamp.starts_with("mca3:"), "{stamp}");
    assert_eq!(position, tagged_position);
    *live = tagged.clone();
}

/// Give the tasks of a live `dreamer.status` the titles and descriptions they
/// have in the sample `name` of set `version`. The published sets keep the
/// words they were recorded with, while the module's words can change; every
/// other member must still be the same. A task has words in both or neither.
fn with_tagged_task_words(testdata: &std::path::Path, version: &str, name: &str, live: &mut Value) {
    let path = testdata
        .join(format!("mc-app-read-samples-{version}"))
        .join(name);
    let tagged: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let tagged = tagged["response"]["result"]["tasks"].as_array().unwrap();
    let live = live["tasks"].as_array_mut().unwrap();
    assert_eq!(live.len(), tagged.len(), "{name}");
    for (task, tagged) in live.iter_mut().zip(tagged) {
        for member in ["title", "description"] {
            assert_eq!(
                task.get(member).is_some(),
                tagged.get(member).is_some(),
                "{name}: {member}"
            );
            if let Some(words) = tagged.get(member) {
                task[member] = words.clone();
            }
        }
    }
}

fn check_samples_v21(testdata: &std::path::Path, search: Vec<u8>) {
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v20"));
    // Search is the only v20 sample whose bytes may differ in v21.
    assert!(samples.insert("search.json".into(), search).is_some());
    check_tagged_samples(testdata, "v21", samples);
}

#[test]
fn samples_v22() {
    use crate::session::Session;

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v21"));
    let mut replica = replica(None);
    for (name, snapshot) in [
        ("meta", Session::app_sample_snapshot()),
        (
            "meta-historian-recovered",
            Session::app_historian_sample_snapshot(0),
        ),
        (
            "meta-historian-failing",
            Session::app_historian_sample_snapshot(2),
        ),
    ] {
        replica.publish(snapshot);
        let method = "session_data.read";
        let params = request(json!({"section":"meta"}));
        let mut response = replica.read(method, &params).unwrap();
        response["as_of_ms"] = json!(1_700_000_000_000_u64);
        let response: Value = serde_json::from_slice(&result_bytes(response)).unwrap();
        let sample =
            json!({"name":name,"request":{"method":method,"params":params},"response":response});
        let text = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap());
        let replaced = samples.insert(format!("{name}.json"), text.into_bytes());
        assert_eq!(replaced.is_some(), name == "meta");
    }
    check_tagged_samples(&testdata, "v22", samples);
}

#[test]
fn samples_v23() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v22"));
    let mut changed = Vec::new();
    for (name, bytes) in &mut samples {
        let mut sample: Value = serde_json::from_slice(bytes).unwrap();
        if sample["response"]["result"]
            .as_object_mut()
            .is_some_and(|result| result.remove("session_kind").is_some())
        {
            changed.push(name.as_str());
            *bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        }
    }
    assert_eq!(
        changed,
        [
            "cache-why.json",
            "fed-app-context-states.json",
            "fed-phone-context-states-unchanged.json",
            "fed-phone-context-states.json",
            "states.json",
        ]
    );
    check_tagged_samples(&testdata, "v23", samples);
}

#[test]
fn samples_v24() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v23"));
    let update = crate::session::Session::app_sample_stretch_update();
    let key = update.key.clone();
    let mut replica = replica(None);
    replica.update(update);

    let params = json!({"session":key});
    let head = replica.read("context.head", &params).unwrap();
    let history = head["messages"][0]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|section| section["kind"] == "history")
        .unwrap();
    assert_eq!(history["items"][0]["kind"], "stretch");
    let section = json!({"session":key,"view":head["as_of"]["view"],"slot":"baseline","section":history["index"]});
    let mut add = |name: &str, method, params, mut result: Value| {
        if let Some(as_of_ms) = result.get_mut("as_of_ms") {
            *as_of_ms = json!(1_700_000_000_000_u64);
        }
        let sample = json!({"name":name,"request":{"method":method,"params":params},"response":{"result":result}});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        assert!(bytes.len() < REPLY_BUDGET, "{name}");
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    };
    add("head-stretches", "context.head", params, head);
    let method = "context.head_section";
    let result = replica.read(method, &section).unwrap();
    let text = result["text"].as_str().unwrap();
    assert!(text.starts_with("<session-history>"));
    assert!(text.contains("## 1-14"));
    add("head-section-stretches", method, section, result);

    let method = "session_data.read";
    let params = json!({"session":key,"section":"token_breakdown"});
    let result = replica.read(method, &params).unwrap();
    let row = &result["row"];
    let items = row["items"].as_array().unwrap();
    assert_eq!(items.last().unwrap()["item"], "summary");
    assert!(items.iter().any(|item| item["item"] == "stretch"));
    let breakdown = Breakdown::from_value(row.clone());
    assert_eq!(breakdown.to_value(), *row);
    assert_eq!(
        serde_json::to_vec(&breakdown).unwrap(),
        serde_json::to_vec(row).unwrap()
    );
    add("token-breakdown-stretches", method, params, result);

    let (update, conn) = crate::session::Session::app_sample_not_sent();
    let key = update.key.clone();
    replica.context = Some(conn);
    replica.update(update);

    let method = "context.states";
    let params = json!({"session":key,"message_ids":["completed-reply","cut-reply"]});
    let mut result = replica.read(method, &params).unwrap();
    let ordinary = result["messages"][0]["items"].as_array().unwrap();
    assert_eq!(ordinary.len(), 1);
    assert!(ordinary[0].get("not_sent").is_none());
    let ordinary_tokens = ordinary[0]["tokens"].as_u64().unwrap();
    assert!(ordinary_tokens > 0);
    let omitted = result["messages"][1]["items"].as_array().unwrap();
    assert_eq!(omitted.len(), 2);
    for (item, kind) in omitted.iter().zip(["tool", "text"]) {
        assert_eq!(item["kind"], kind);
        assert_eq!(item["not_sent"], true, "cut reply's {kind} item");
        assert_eq!(item["tokens"], 0);
    }
    without_call_tokens(&mut result);
    add("states-not-sent", method, params, result);

    let method = "session_data.read";
    let params = json!({"session":key,"section":"token_breakdown"});
    let result = replica.read(method, &params).unwrap();
    let parts = result["row"]["parts"].as_array().unwrap();
    let tokens = |name: &str| {
        parts.iter().find(|part| part["part"] == name).unwrap()["tokens"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(tokens("history_raw"), ordinary_tokens);
    assert_eq!(tokens("tool_calls_results"), 0);
    add("token-breakdown-not-sent", method, params, result);

    let method = "context.search";
    let params = json!({"query":"file","scope":{"session":key},"sources":["message"]});
    let result = replica.read(method, &params).unwrap();
    let hits = result["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["message_id"], "cut-reply");
    // The search index puts the label in front of each part the model never
    // received, so the snippet carries it; a hit has no separate flag,
    // because one message can hold both sent and unsent text.
    assert_eq!(
        hits[0]["snippet"],
        "(not sent to the model)\nI will read the file."
    );
    assert!(hits[0].get("not_sent").is_none());
    add("search-not-sent", method, params, result);

    check_tagged_samples(&testdata, "v24", samples);
}

#[test]
fn samples_v25() {
    use crate::replica::sharing::State;

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v24"));
    let fixture = super::fixture_tests::Fixture::new();
    let mut replica = fixture.replica();
    let conn = fixture.context();
    conn.execute("DELETE FROM replica_outbox", []).unwrap();
    let method = "memories.stats";
    let params = json!({"level":"global"});
    for (name, sharing, expected) in [
        (
            "memory-sharing-on",
            State::On,
            json!({"state":"on","waiting_changes":0}),
        ),
        (
            "memory-sharing-disabled",
            State::Disabled,
            json!({"state":"off","reason":"disabled","waiting_changes":2}),
        ),
        (
            "memory-sharing-not-set-up",
            State::NotSetUp,
            json!({"state":"off","reason":"not_set_up","waiting_changes":2}),
        ),
        (
            "memory-sharing-unreachable",
            State::Unreachable,
            json!({"state":"waiting","reason":"unreachable","waiting_changes":2}),
        ),
        (
            "memory-sharing-moving",
            State::Moving,
            json!({"state":"waiting","reason":"moving","waiting_changes":2}),
        ),
    ] {
        if sharing == State::Disabled {
            conn.execute_batch("INSERT INTO replica_outbox(kind, local_id, revision, base_revision, change, created_at, state, actor) VALUES
                ('memory', 1001, 1, 0, 'create', 0, 'pending', 'test'),
                ('memory', 1002, 1, 0, 'create', 0, 'sending', 'test');").unwrap();
        }
        replica.sharing.set(sharing);
        let mut result = replica.read(method, &params).unwrap();
        assert_eq!(result["memory_sharing"], expected);
        // This is the same owner and the same reply apart from the new member.
        let prior: Value = serde_json::from_slice(&samples["memories-stats-global.json"]).unwrap();
        result["as_of_ms"] = prior["response"]["result"]["as_of_ms"].clone();
        let mut prior_members = result.clone();
        prior_members
            .as_object_mut()
            .unwrap()
            .remove("memory_sharing");
        assert_eq!(
            serde_json::to_vec(&prior_members).unwrap(),
            serde_json::to_vec(&prior["response"]["result"]).unwrap()
        );

        let sample = json!({"name":name,"request":{"method":method,"params":params},"response":{"result":result}});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    }
    check_tagged_samples(&testdata, "v25", samples);
}

#[test]
fn samples_v26() {
    use crate::memory_categories::pack_state_tests::{context, reports, PROJECT};
    use crate::session::Session;

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v25"));
    for (state, expected) in reports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = crate::store::Store::open(&path).unwrap();
        store.keep_memory_context(&key(), context(state, PROJECT));
        save_fixture(&store, &Session::app_sample_snapshot(), None);
        let context_path = dir.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&context_path).unwrap());

        let readonly = |path: &std::path::Path| {
            Some(Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap())
        };
        let mut replica = replica(readonly(&context_path));
        replica.snapshots.clear();
        replica.store = readonly(&path);
        replica.load();
        replica
            .sharing
            .set(crate::replica::sharing::State::Disabled);
        for (name, method, params, pointer) in [
            (
                format!("meta-memory-pack-{state}"),
                "session_data.read",
                request(json!({"section":"meta"})),
                "/result/row/memory_packs/project",
            ),
            (
                format!("memories-stats-memory-pack-{state}"),
                "memories.stats",
                json!({"level":"project","owner":PROJECT}),
                "/result/memory_packs/project",
            ),
        ] {
            let mut result = replica.read(method, &params).unwrap();
            result["as_of_ms"] = json!(1_700_000_000_000_u64);
            let mut expected = expected.clone();
            if state == "chosen" {
                let pack = result
                    .pointer_mut(pointer.strip_prefix("/result").unwrap())
                    .unwrap();
                assert_eq!(*pack, expected, "{name}: live pack");
                // This sample records the 1.1.0 build's reply. Put back that
                // build's version before computing the reply's content revision.
                pack["version"] = json!("1.1.0");
                expected["version"] = json!("1.1.0");
                if method == "session_data.read" {
                    result["version"] = json!(version(&result["row"]));
                }
            }
            let response: Value =
                serde_json::from_slice(&reply_bytes(method, result).unwrap()).unwrap();
            assert_eq!(response.pointer(pointer), Some(&expected), "{name}");
            let sample = json!({"name":name,"request":{"method":method,"params":params},"response":response});
            let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap());
            assert!(samples
                .insert(format!("{name}.json"), bytes.into_bytes())
                .is_none());
        }
    }
    check_tagged_samples(&testdata, "v26", samples);
}

/// The tagged sample set `mc-app-read-samples-v27`: the v26 set, with each
/// `sessions.page` row's `note_count` and each `dreamer.status` task's
/// `title` and `description` where its kind has them. Every v26 sample of
/// those two reads is read again from the fixture store with the request
/// it recorded; every other v26 file is copied byte for byte.
///
/// Regenerate deliberately from the workspace root:
/// `MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib
/// app_read::tests::samples_v27 -- --exact`.
#[test]
fn samples_v27() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let v26 = tagged_json_samples(&testdata.join("mc-app-read-samples-v26"));
    let mut samples = v26.clone();
    let fixture = super::fixture_tests::Fixture::new();
    let mut replica = fixture.replica();
    let mut changed = Vec::new();
    for (name, bytes) in &v26 {
        let mut sample: Value = serde_json::from_slice(bytes).unwrap();
        let method = sample["request"]["method"].as_str().unwrap().to_owned();
        if !matches!(method.as_str(), "sessions.page" | "dreamer.status") {
            continue;
        }
        // A refusal has no row to add a member to.
        let Ok(mut result) = replica.read(&method, &sample["request"]["params"]) else {
            continue;
        };
        result["as_of_ms"] = json!(1_700_000_000_000_u64);
        // An app pinned to v26 reads the new body: without the new members
        // it is the v26 body.
        super::without_dreamer_included(&method, &mut result);
        if method == "dreamer.status" {
            with_tagged_task_words(&testdata, "v27", name, &mut result);
        }
        let mut prior = result.clone();
        super::without_v27_members(&method, &mut prior);
        assert_eq!(prior, sample["response"]["result"], "{name}");
        sample["response"]["result"] = result;
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        if bytes != v26[name] {
            changed.push(name.clone());
        }
        samples.insert(name.clone(), bytes);
    }
    // The fixture's other dreamer samples show no task with a kind
    // (`dreamer-status-forms`) or no task at all, and the empty sessions
    // page no row, so they stay as they were.
    assert_eq!(
        changed,
        [
            "dreamer-status.json",
            "fed-app-sessions-page.json",
            "sessions-page-2.json",
            "sessions-page.json",
        ]
    );
    check_tagged_samples(&testdata, "v27", samples);
}

#[test]
fn samples_v28() {
    use super::fixture_tests::{head, Fixture, PROJECT, T};

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let v27 = tagged_json_samples(&testdata.join("mc-app-read-samples-v27"));
    let mut samples = v27.clone();
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let sample_bytes = |sample: &Value| {
        format!("{}\n", serde_json::to_string_pretty(sample).unwrap()).into_bytes()
    };
    let mut changed = Vec::new();
    for (name, bytes) in &v27 {
        let mut sample: Value = serde_json::from_slice(bytes).unwrap();
        let method = sample["request"]["method"].as_str().unwrap();
        if !matches!(method, "facts.page" | "dreamer.run")
            || sample["response"].get("error").is_some()
        {
            continue;
        }
        let mut result = replica.read(method, &sample["request"]["params"]).unwrap();
        result["as_of_ms"] = json!(T);
        let mut prior = result.clone();
        super::without_fact_sessions_and_run_actions(method, &mut prior);
        sample["response"]["result"] = prior;
        assert_eq!(
            &sample_bytes(&sample),
            bytes,
            "old reply bytes changed in {name}"
        );
        sample["response"]["result"] = result;
        let bytes = sample_bytes(&sample);
        if bytes != v27[name] {
            changed.push(name.clone());
            samples.insert(name.clone(), bytes);
        }
    }
    assert_eq!(
        changed,
        [
            "dreamer-run-running.json",
            "dreamer-run.json",
            "facts-page-2.json",
            "facts-page.json",
            "fed-app-dreamer-run.json",
            "fed-app-facts-page.json"
        ]
    );

    let id = super::dreamer_tests::seed_action_run(&fixture.context());
    for (name, method, params) in [
        (
            "facts-page-by-session",
            "facts.page",
            json!({"project":PROJECT,"session":head()}),
        ),
        ("dreamer-run-actions", "dreamer.run", json!({"id":id})),
    ] {
        let mut result = replica.read(method, &params).unwrap();
        result["as_of_ms"] = json!(T);
        let sample = json!({"name":name,"request":{"method":method,"params":params},"response":{"result":result}});
        assert!(samples
            .insert(format!("{name}.json"), sample_bytes(&sample))
            .is_none());
    }
    check_tagged_samples(&testdata, "v28", samples);
}

#[test]
fn samples_v29() {
    use super::fixture_tests::{Fixture, T};

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v28"));
    let fixture = Fixture::new();
    fixture.seed_dropped_kinds();
    super::dreamer_tests::seed_action_run(&fixture.context());
    let mut replica = fixture.replica();
    let mut changed = Vec::new();
    for (name, bytes) in &mut samples {
        let mut sample: Value = serde_json::from_slice(bytes).unwrap();
        if sample["request"]["method"] != "dreamer.run" || sample["response"].get("error").is_some()
        {
            continue;
        }
        let original = &sample["response"]["result"];
        let mut result = replica
            .read("dreamer.run", &sample["request"]["params"])
            .unwrap();
        result["as_of_ms"] = json!(T);
        let mut prior = result.clone();
        prior["run"]["dropped"] = original["run"]["dropped"].clone();
        assert_eq!(
            &prior, original,
            "only the dropped list may change in {name}"
        );
        if &result != original {
            let dropped = result["run"]["dropped"].as_array().unwrap();
            assert_eq!(dropped.len(), 13);
            assert_eq!(
                dropped
                    .iter()
                    .filter_map(|entry| entry["kind"].as_str())
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                12
            );
            assert_eq!(
                dropped.last().unwrap(),
                &json!({"reason":"memory #22 left unsorted"})
            );
            sample["response"]["result"] = result;
            *bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
            changed.push(name.clone());
        }
    }
    assert_eq!(changed, ["dreamer-run.json", "fed-app-dreamer-run.json"]);
    check_tagged_samples(&testdata, "v29", samples);
}

#[test]
fn samples_v30() {
    use super::fixture_tests::{Fixture, EMPTY, PROJECT};

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v29"));
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let encode = |sample: &Value| {
        format!("{}\n", serde_json::to_string_pretty(sample).unwrap()).into_bytes()
    };
    let mut changed = Vec::new();
    for (name, bytes) in &mut samples {
        let mut sample: Value = serde_json::from_slice(bytes).unwrap();
        if sample["request"]["method"] != "dreamer.status"
            || sample["response"].get("error").is_some()
        {
            continue;
        }
        let mut result = sample_dreamer_status(&mut replica, &sample["request"]["params"]);
        with_tagged_task_words(&testdata, "v30", name, &mut result);
        let mut prior = result.clone();
        assert_eq!(
            prior.as_object_mut().unwrap().remove("included"),
            Some(json!(true)),
            "{name}"
        );
        sample["response"]["result"] = prior;
        assert_eq!(
            encode(&sample),
            *bytes,
            "only included may change in {name}"
        );
        sample["response"]["result"] = result;
        *bytes = encode(&sample);
        changed.push(name.clone());
    }
    assert_eq!(
        changed,
        [
            "dreamer-status-empty.json",
            "dreamer-status-forms.json",
            "dreamer-status.json",
            "fed-app-dreamer-status.json",
        ]
    );
    for (name, listed, included) in [
        ("dreamer-status-excluded", PROJECT, false),
        ("dreamer-status-included-unscheduled", EMPTY, true),
    ] {
        let params = json!({"project": EMPTY});
        let mut replica =
            fixture.replica_with_user_config(json!({"dreamer":{"projects":[listed]}}));
        let result = sample_dreamer_status(&mut replica, &params);
        assert_eq!(result["enabled"], true, "{name}");
        assert_eq!(result["included"], included, "{name}");
        assert_eq!(result["tasks"], json!([]), "{name}");
        let sample = json!({"name":name,"request":{"method":"dreamer.status","params":params},"response":{"result":result}});
        assert!(samples
            .insert(format!("{name}.json"), encode(&sample))
            .is_none());
    }
    check_tagged_samples(&testdata, "v30", samples);
}

#[test]
fn samples_v31() {
    use super::fixture_tests::{head, Fixture, PROJECT, T};

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v30"));
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let method = "notes.page";
    let params = json!({"project":PROJECT,"session":head(),"type":"session","status":"active"});
    let mut result = replica.read(method, &params).unwrap();
    result["as_of_ms"] = json!(T);
    let notes = result["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["session"], params["session"]);
    assert_eq!(notes[0]["type"], "session");
    assert_eq!(notes[0]["status"], "active");

    let mut without_runner = params.clone();
    without_runner["session"]
        .as_object_mut()
        .unwrap()
        .remove("runner");
    let refusal = replica.read(method, &without_runner).unwrap_err();
    assert_eq!(refusal.code, "invalid_params");
    assert_eq!(refusal.detail, Some(json!({"field":"runner"})));

    for (name, params, response) in [
        ("notes-page-session", params, json!({"result":result})),
        (
            "notes-page-session-without-runner",
            without_runner,
            json!({"error":refusal}),
        ),
    ] {
        let sample =
            json!({"name":name,"request":{"method":method,"params":params},"response":response});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    }
    check_tagged_samples(&testdata, "v31", samples);
}

#[test]
fn samples_v34() {
    use super::fixture_tests::{Fixture, PROJECT, T};

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v33"));
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let method = "memories.page";
    let mut answer = |params: &Value| {
        let mut result = replica.read(method, params).unwrap();
        super::without_text_changed_at(method, &mut result);
        result["as_of_ms"] = json!(T);
        result
    };
    // Rerun the recorded search requests before carrying their bytes forward.
    for (name, bytes) in &samples {
        let sample: Value = serde_json::from_slice(bytes).unwrap();
        let request = &sample["request"];
        let params = &request["params"];
        if request["method"] == method && params["text"].is_string() {
            assert_eq!(answer(params), sample["response"]["result"], "{name}");
        }
    }
    for (name, params, expected) in [
        (
            "memories-page-search-partial",
            json!({"level":"project","owner":PROJECT,"text":"thresh execu"}),
            6,
        ),
        (
            "memories-page-search-global",
            json!({"level":"global","text":"ISTAN work"}),
            21,
        ),
    ] {
        let result = answer(&params);
        let rows = result["memories"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{name}");
        assert_eq!(rows[0]["id"], expected, "{name}");
        let sample = json!({"name":name,"request":{"method":method,"params":params},"response":{"result":result}});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    }
    check_tagged_samples(&testdata, "v34", samples);
}

/// Replay the recorded direct reads that carry memory rows. Compare the
/// earlier shape before replacing it so the new sample only adds the timestamp.
pub(crate) fn update_v36_memory_samples(samples: &mut BTreeMap<String, Vec<u8>>) {
    use super::fixture_tests::{Fixture, T};

    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    for (name, bytes) in samples {
        if !name.starts_with("memories-") {
            continue;
        }
        let mut sample: Value = serde_json::from_slice(bytes).unwrap();
        let method = sample["request"]["method"].as_str().unwrap();
        let prior = &sample["response"]["result"];
        if !matches!(method, "memories.page" | "memories.get") || prior.is_null() {
            continue;
        }
        let mut result = replica.read(method, &sample["request"]["params"]).unwrap();
        result["as_of_ms"] = json!(T);
        let mut old_shape = result.clone();
        super::without_text_changed_at(method, &mut old_shape);
        assert_eq!(&old_shape, prior, "{name}");
        sample["response"]["result"] = result;
        *bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
    }
}

fn sample_dreamer_status(replica: &mut Replica, params: &Value) -> Value {
    let mut result = replica.read("dreamer.status", params).unwrap();
    result["as_of_ms"] = json!(super::fixture_tests::T);
    result
}

fn check_dreamer_status_sample(name: &str, listed: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/mc-app-read-samples-v30")
        .join(format!("{name}.json"));
    let sample: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(sample["request"]["method"], "dreamer.status");
    let fixture = super::fixture_tests::Fixture::new();
    let mut replica = fixture.replica_with_user_config(json!({"dreamer":{"projects":[listed]}}));
    assert_eq!(
        sample_dreamer_status(&mut replica, &sample["request"]["params"]),
        sample["response"]["result"],
        "live status differs from {name}"
    );
}

#[test]
fn dreamer_status_sample_excluded_matches_live_output() {
    check_dreamer_status_sample("dreamer-status-excluded", super::fixture_tests::PROJECT);
}

#[test]
fn dreamer_status_sample_included_unscheduled_matches_live_output() {
    check_dreamer_status_sample(
        "dreamer-status-included-unscheduled",
        super::fixture_tests::EMPTY,
    );
}

#[test]
fn samples_v39_memory_visibility() {
    use super::fixture_tests::{Fixture, PROJECT, T};

    let fixture = Fixture::new();
    let conn = fixture.context();
    for (id, category, sensitive, content) in [
        (
            601,
            "not-installed-for-app-sample:settings",
            false,
            "A memory shared from another pack.",
        ),
        (
            602,
            "swe:architecture",
            true,
            "A sensitive memory of an installed pack.",
        ),
        (
            603,
            "swe:retired-for-app-sample",
            false,
            "An old category of an installed pack.",
        ),
        (604, "OLD_TAG", false, "A memory written before packs."),
        (605, "mc:unmapped", false, "A memory filed by the module."),
    ] {
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, sensitive, origin_category, content,
              normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES
              (?1, 'project', ?2, ?3, ?4, 'ARCHITECTURE', ?5, ?6, ?7, ?7, ?7, ?7)",
            rusqlite::params![id, PROJECT, category, sensitive, content, format!("app-sample-{id}"), T],
        ).unwrap();
    }
    let mut replica = fixture.replica();
    let page_params = json!({"level":"project","owner":PROJECT});
    let page = replica.read("memories.page", &page_params).unwrap();
    let listed = page["memories"].as_array().unwrap();
    for id in 601..=605 {
        let row = listed.iter().find(|row| row["id"] == id).unwrap();
        let get = replica.read("memories.get", &json!({"id":id})).unwrap();
        if id == 601 {
            assert_eq!(row["hidden_from_agents"], "pack_not_installed");
            assert_eq!(
                get["memory"]["hidden_from_agents"],
                row["hidden_from_agents"]
            );
            assert_eq!(
                get["memory"]["content"],
                "A memory shared from another pack."
            );
        } else {
            assert!(row.get("hidden_from_agents").is_none(), "{row}");
            assert!(get["memory"].get("hidden_from_agents").is_none(), "{get}");
        }
    }

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v38"));
    let params = json!({"level":"project","owner":PROJECT,"limit":3,"category":"not-installed-for-app-sample:settings"});
    for (name, method, params) in [
        ("memories-page-pack-not-installed", "memories.page", params),
        (
            "memories-get-pack-not-installed",
            "memories.get",
            json!({"id":601}),
        ),
    ] {
        let mut result = replica.read(method, &params).unwrap();
        result["as_of_ms"] = json!(T);
        let sample = json!({"name":name,"request":{"method":method,"params":params},"response":{"result":result}});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    }
    check_tagged_samples(&testdata, "v39", samples);
}

pub(super) fn tagged_json_samples(root: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_to_string(root.join("SHA256SUMS"))
        .unwrap()
        .lines()
        .map(|line| {
            let (_, name) = line.split_once("  ").unwrap();
            (name.to_owned(), std::fs::read(root.join(name)).unwrap())
        })
        .collect()
}

pub(super) fn check_tagged_samples(
    testdata: &std::path::Path,
    version: &str,
    samples: BTreeMap<String, Vec<u8>>,
) {
    check_samples(
        &testdata.join(format!("mc-app-read-samples-{version}")),
        samples,
    );
}

/// The legacy sample directories predate the optional structured causes.
/// Keep their original refusal fields without freezing out the new entries.
pub(super) fn without_read_causes(mut error: Value) -> Value {
    if let Some(detail) = error.get_mut("detail").and_then(Value::as_object_mut) {
        if detail.remove("causes").is_some() && detail.is_empty() {
            error.as_object_mut().unwrap().remove("detail");
        }
    }
    error
}

/// Compare `samples` with the files of `root` and their checksums, or write
/// them there when `MC_REGENERATE_APP_READ_SAMPLES` is set.
pub(crate) fn check_samples(root: &std::path::Path, samples: BTreeMap<String, Vec<u8>>) {
    let set = root.file_name().unwrap().to_string_lossy().into_owned();
    let mut root = root.to_owned();
    let output = std::env::var_os("MC_REGENERATE_APP_READ_SAMPLES");
    let regenerate = output.is_some();
    if let Some(output) = output.filter(|value| value != "1") {
        root = output.into();
    }
    let mut sums = String::new();
    if regenerate {
        std::fs::create_dir_all(&root).unwrap();
    }
    for (name, bytes) in samples {
        let path = root.join(&name);
        let current = std::fs::read(&path);
        if regenerate && current.as_ref().ok() != Some(&bytes) {
            std::fs::write(path, &bytes).unwrap();
        } else {
            assert_eq!(current.unwrap(), bytes, "stale sample {name} of {set}");
        }
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(&bytes)));
    }
    if regenerate {
        std::fs::write(root.join("SHA256SUMS"), &sums).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(root.join("SHA256SUMS")).unwrap(),
        sums,
        "stale checksums of {set}"
    );
}

#[tokio::test]
async fn watch_enforces_global_tracking_limits_expired_cursors_and_clean_end() {
    let mut replica = replica(None);
    let params = json!({"sessions":[key()]});
    let mut watches = Vec::new();
    for caller in 0..32 {
        watches.push(
            replica
                .subscribe(format!("caller-{caller}"), &params)
                .unwrap(),
        );
    }
    assert_eq!(
        replica
            .subscribe("another".into(), &params)
            .err()
            .unwrap()
            .code,
        "watch_limit_exceeded"
    );
    drop(watches);
    let mut first = replica.subscribe("direct".into(), &params).unwrap();
    let cursor = first.recv().await.unwrap().unwrap()["cursor"].clone();
    drop(first);
    for _ in 0..257 {
        replica.watches.changed(key());
    }
    let mut expired = replica
        .subscribe(
            "direct".into(),
            &json!({"sessions":[key()],"cursor":cursor}),
        )
        .unwrap();
    assert_eq!(expired.recv().await.unwrap().unwrap()["kind"], "resync");
    drop(expired);
    let mut watches = Vec::new();
    for group in 0..9 {
        let mut sessions = Vec::new();
        for i in 0..32 {
            let mut snapshot = fixture();
            snapshot.key.session = format!("{group}-{i}");
            sessions.push(snapshot.key.clone());
            replica.snapshots.insert(snapshot.key.clone(), snapshot);
        }
        let result = replica.subscribe(format!("group-{group}"), &json!({"sessions":sessions}));
        if group == 8 {
            assert_eq!(result.err().unwrap().code, "watch_limit_exceeded");
        } else {
            watches.push(result.unwrap());
        }
    }
    let app = AppRead::new(None, None);
    app.publish(fixture());
    let mut sub = app.watch("direct".into(), params).await.unwrap();
    sub.recv().await.unwrap().unwrap();
    let exit = app.observe_exit();
    drop(app);
    // Hang guard for a test that took <30 ms on Linux (750 ms at 25× for Windows Arm).
    exit.recv_timeout(std::time::Duration::from_secs(60))
        .expect("dropping the last app reader handle must shut down its thread");
    assert!(sub
        .recv()
        .now_or_never()
        .expect("the watch must be closed once its owner has exited")
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn app_optional_nulls_match_omitted_fields_and_search_refuses_identity_aliases() {
    let (_dir, conn) = search_db();
    let mut replica = replica(Some(conn));
    let meta = replica
        .read(
            "session_data.read",
            &request(json!({"section":"meta","if_version":null})),
        )
        .unwrap();
    assert_eq!(meta["state"], "ready");
    assert_eq!(
        replica
            .read(
                "context.cache_why",
                &request(json!({"producers":[{"producer_ref":"p","at_ms":null}]}))
            )
            .unwrap()["join"],
        "unavailable"
    );
    let query = json!({"query":"needle absent","scope":{"session":key()},"sources":["message"],"cursor":null});
    let first = replica.read("context.search", &query).unwrap();
    assert_eq!(first["hits"].as_array().unwrap().len(), 50);
    let mut query = query;
    query["cursor"] = first["next_cursor"].clone();
    assert_eq!(
        replica.read("context.search", &query).unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    let mut watch = replica
        .subscribe("direct".into(), &json!({"sessions":[key()],"cursor":null}))
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    let mut other = fixture();
    other.key.harness = "pi".into();
    replica.snapshots.insert(other.key.clone(), other);
    assert_eq!(
        replica.read("context.search", &query).unwrap_err().code,
        "session_ambiguous"
    );
}

#[tokio::test]
async fn archive_message_identity_survives_cut_restart_and_revert() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    save_fixture(&store, &fixture(), None);
    let mut cut = fixture();
    cut.base = 4;
    cut.messages.clear();
    cut.compartments[0].last_message_id = "m3".into();
    cut.compartments[0].last_message_ordinal = 3;
    store.save_app_snapshot(&cut).unwrap();
    // The summary the cut stands for, as the session stored it.
    let (_context, context_path, _) = summary_db(3);
    let app = AppRead::new(Some(store.path.clone()), Some(context_path.clone()));
    let states = app
        .read("context.states", request(json!({"message_ids":["m2"]})))
        .await
        .unwrap();
    assert_eq!(states["messages"][0]["state"], "summarized");
    let compartment = app
        .read(
            "context.compartment",
            request(json!({"compartment_id":"1"})),
        )
        .await
        .unwrap();
    assert_eq!(compartment["compartment"]["first_at_ms"], 10);
    assert_eq!(compartment["compartment"]["last_at_ms"], 30);
    let mut reverted = fixture();
    reverted.base = 1;
    reverted.newest = 1;
    reverted.messages.retain(|_, message| message.ordinal == 1);
    reverted.compartments.clear();
    // A revert deletes the summaries it forgets from `context.db`.
    crate::sqlite_checkpoint::open_context(&context_path, Default::default())
        .unwrap()
        .execute("DELETE FROM compartments", [])
        .unwrap();
    save_fixture(&store, &reverted, Some(2));
    app.publish(reverted);
    let states = app
        .read("context.states", request(json!({"message_ids":["m2"]})))
        .await
        .unwrap();
    assert_eq!(states["messages"][0]["state"], "outside");
    let conn = Connection::open(&store.path).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM app_read_message_index", [], |row| {
            crate::store::read_unsigned::<u64>(row, 0)
        })
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn cold_session_records_preserve_runner_identity_and_unready_reads_are_transient() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    store
        .save(&key(), &crate::store::Durable::default())
        .unwrap();
    let app = AppRead::new(Some(store.path.clone()), None);
    let mut wrong = request(json!({"section":"meta"}));
    wrong["session"]["runner"] = json!("opencode2");
    let mismatch = app.read("session_data.read", wrong).await.unwrap_err();
    assert_eq!(mismatch.code, "session_runner_mismatch");
    assert_eq!(mismatch.detail.unwrap()["runner"], "thalamus-harness");
    assert_eq!(
        app.read("session_data.read", request(json!({"section":"meta"})))
            .await
            .unwrap_err()
            .code,
        "store_unavailable"
    );
    let mut unready = fixture();
    unready.ready = false;
    app.publish(unready);
    assert_eq!(
        app.read("context.states", request(json!({"message_ids":["m1"]})))
            .await
            .unwrap_err()
            .code,
        "store_unavailable"
    );
    assert_eq!(
        app.read(
            "session_data.read",
            request(json!({"section":"token_breakdown"}))
        )
        .await
        .unwrap_err()
        .code,
        "store_unavailable"
    );
    app.publish(fixture());
    assert_eq!(
        app.read("context.states", request(json!({"message_ids":["m1"]})))
            .await
            .unwrap()["state"],
        "ready"
    );
}

#[test]
fn incremental_boundary_timestamps_fill_when_the_message_arrives_later() {
    let (_dir, _, conn) = summary_db(1);
    let mut replica = replica(Some(conn));
    replica.snapshots.clear();
    let mut first = fixture();
    let boundary = first.messages.remove("m1").unwrap();
    let header = Arc::new(Header {
        base: first.base,
        newest: first.newest,
        ready: first.ready,
        meta: first.meta.clone(),
        breakdown: first.breakdown.clone(),
        window: first.window,
    });
    replica.publish(first);
    let show = |replica: &mut Replica| {
        let asked = request(json!({"compartment_id":"1"}));
        let read = replica.read("context.compartment", &asked).unwrap();
        [
            read["compartment"]["first_at_ms"].clone(),
            read["compartment"]["last_at_ms"].clone(),
        ]
    };
    assert_eq!(
        show(&mut replica),
        [Value::Null, Value::Null],
        "no time is known before the message arrives"
    );
    replica.update(Update {
        head: Default::default(),
        key: key(),
        header,
        rows: vec![("m1".into(), boundary)],
        reset_from: None,
        prune_before: None,
        summaries_changed: false,
        decisions: None,
        reverted: false,
        whole: false,
    });
    assert_eq!(show(&mut replica), [10, 10]);
}

/// A snapshot as versions before 5 saved it, whole, as JSON, with the
/// summary JSON those versions held too.
fn legacy_json(snapshot: &Snapshot) -> Value {
    json!({
        "key": snapshot.key,
        "base": snapshot.base,
        "newest": snapshot.newest,
        "ready": snapshot.ready,
        "meta": snapshot.meta,
        "breakdown": snapshot.breakdown,
        "compartments": [{"compartment_id":"1","ordinal":1,"title":"Earlier work","first_message_id":"m1","last_message_id":"m1","first_message_ordinal":1,"last_message_ordinal":1,"first_at_ms":10,"last_at_ms":10,"message_count":1,"importance":70,"summary_markdown":"A summary","tiers":{"p1":"detail","p2":"short","p3":"tiny","p4":"cue"}}],
        "messages": snapshot.messages.iter().map(|(mid, message)| (mid.clone(), json!({"ordinal":message.ordinal,"at_ms":message.at_ms,"row":message.row.to_value(mid)}))).collect::<Map<_, _>>(),
        "decisions": snapshot.decisions,
    })
}

#[tokio::test]
async fn schema_four_app_read_snapshots_migrate_without_changing_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA user_version=4; CREATE TABLE app_read_snapshots(runner TEXT,harness TEXT,session TEXT,snapshot TEXT,PRIMARY KEY(runner,harness,session)); CREATE TABLE app_read_decisions(runner TEXT,harness TEXT,session TEXT,decisions TEXT,PRIMARY KEY(runner,harness,session));").unwrap();
    let mut snapshot = fixture();
    // Recent, so the store does not expire it when it opens.
    snapshot.decisions =
        vec![json!({"view_version":1,"status":"accepted","at_ms":now_ms() - 1_000})];
    // Both read the session's summary from the same `context.db`.
    let (_context, context_path, _) = summary_db(1);
    let before = AppRead::new(None, Some(context_path.clone()));
    let mut live_snapshot = snapshot.clone();
    live_snapshot.meta["memory_packs"] = super::memory_packs(None);
    before.publish(live_snapshot);
    for session in ["s", "another"] {
        let mut saved = snapshot.clone();
        saved.key.session = session.into();
        conn.execute(
            "INSERT INTO app_read_snapshots VALUES(?1,?2,?3,?4)",
            params![
                saved.key.runner,
                saved.key.harness,
                session,
                legacy_json(&saved).to_string()
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO app_read_snapshots VALUES('runner','test','broken','not JSON')",
        [],
    )
    .unwrap();
    // Decisions written after the last snapshot must still take precedence.
    conn.execute(
        "INSERT INTO app_read_decisions VALUES(?1,?2,'another','[]')",
        params![snapshot.key.runner, snapshot.key.harness],
    )
    .unwrap();
    drop(conn);
    let store = crate::store::Store::open(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .unwrap(),
        crate::store::SCHEMA_VERSION
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='app_read_snapshots'",
            [],
            |row| crate::store::read_unsigned::<u64>(row, 0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM app_read_headers", [], |row| {
            crate::store::read_unsigned::<u64>(row, 0)
        })
        .unwrap(),
        2
    );
    let after = AppRead::new(Some(path.clone()), Some(context_path));
    for (op, params) in [
        ("session_data.read", json!({"section":"meta"})),
        ("session_data.read", json!({"section":"token_breakdown"})),
        (
            "context.states",
            json!({"message_ids":["m1","m2","m3","missing"]}),
        ),
        ("context.compartment", json!({"compartment_id":"1"})),
        (
            "context.cache_why",
            json!({"producers":[{"producer_ref":"step-1","at_ms":10}]}),
        ),
    ] {
        let params = request(params);
        let expected = before.read(op, params.clone()).await.unwrap();
        let mut actual = after.read(op, params).await.unwrap();
        // The envelope records request time, not checkpoint content.
        actual["as_of_ms"] = expected["as_of_ms"].clone();
        assert_eq!(result_bytes(actual), result_bytes(expected), "changed {op}");
    }
    assert_eq!(
        store.app_decisions(&SessionRef::new(
            &snapshot.key.runner,
            &snapshot.key.harness,
            "another"
        )),
        Vec::<Value>::new()
    );
    drop(store);
    drop(crate::store::Store::open(&path).unwrap());
    assert_eq!(
        conn.query_row("SELECT count(*) FROM app_read_headers", [], |row| {
            crate::store::read_unsigned::<u64>(row, 0)
        })
        .unwrap(),
        2
    );
}

/// A breakdown keeps its summary items apart, yet reads, compares and
/// serializes as the one object it stands for. A checkpoint header copies
/// the items' JSON and writes the bytes a full serialization writes.
#[test]
fn a_breakdown_reads_and_serializes_as_the_whole_object() {
    #[derive(Serialize)]
    struct Whole<'a> {
        base: u64,
        newest: u64,
        ready: bool,
        meta: &'a Value,
        breakdown: &'a Value,
    }
    let summary = |id: &str, tier: u8| json!({"item":"summary","compartment_id":id,"tier":tier,"tokens":40,"source":"counted"});
    let leading = json!({"item":"memory","tokens":2,"source":"counted"});
    let meta = json!({"session_id":"s\u{1}\"é","compartment_count":2});
    for whole in [
        json!({"as_of":{"step_ref":"m\"3","at_ms":30},"items":[leading.clone(), summary("1", 2), summary("2", 1)],"managed":{"value":true},"total":{"tokens":80},"zz":"é\n"}),
        json!({"items":[summary("1", 3)],"total":null}),
        json!({"items":[leading.clone()],"total":1}),
        json!({"items":[],"total":null}),
        json!({"total":{"tokens":123}}),
        Value::Null,
    ] {
        let breakdown = Breakdown::from_value(whole.clone());
        assert_eq!(breakdown.to_value(), whole);
        assert_eq!(serde_json::to_value(&breakdown).unwrap(), whole);
        assert_eq!(
            serde_json::to_string(&breakdown).unwrap(),
            serde_json::to_string(&whole).unwrap()
        );
        let header = Header {
            base: 3,
            newest: 9,
            ready: true,
            meta: meta.clone(),
            breakdown,
            window: None,
        };
        let full = serde_json::to_string(&Whole {
            base: 3,
            newest: 9,
            ready: true,
            meta: &meta,
            breakdown: &whole,
        })
        .unwrap();
        assert_eq!(header.json(), full);
        assert_eq!(serde_json::to_string(&header).unwrap(), full);
        let loaded: Header = serde_json::from_str(&header.json()).unwrap();
        assert!(loaded == header);
        assert!(Breakdown::from_value(whole.clone()) == header.breakdown);
        if let Some(items) = whole
            .get("items")
            .filter(|items| !items.as_array().unwrap().is_empty())
        {
            let mut other = whole.clone();
            other["items"].as_array_mut().unwrap().pop();
            assert!(Breakdown::from_value(other) != header.breakdown, "{items}");
        }
    }
}
