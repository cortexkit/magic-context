use super::*;
use crate::app_read::project_removal::{ReceiptEntry, Scope, Selection};
use crate::replica::sharing::State;
use std::sync::atomic::{AtomicI64, Ordering};

#[path = "transport_project_leftovers_tests.rs"]
mod leftovers_tests;

const REVIEW: &str = "project.removal_review";
const STATUS: &str = "project.removal_status";
const COMPUTER: &str = "0123456789abcdef0123456789abcdef";
const NOW: i64 = 1_800_000_000_000;
const DAYS_30: i64 = 30 * 24 * 60 * 60 * 1000;
const NEVER_SEEN: &str = "pj-never-seen";

fn removal_handler(fixture: &Fixture, sharing: State) -> Handler {
    let mut handler = handler(fixture);
    handler.module.set_test_removal_sharing(sharing);
    handler.removal_inputs = Some(RemovalTestInputs {
        computer: COMPUTER.into(),
        now: AtomicI64::new(NOW),
        receipts: Mutex::default(),
    });
    handler
}

fn removal_fixture() -> Fixture {
    let fixture = Fixture::new();
    let context = fixture.context();
    let store = crate::store::Store::open(&fixture.dir.path().join("sessions.db")).unwrap();
    for (session, preset) in [("quick", "session"), ("unknown", "future-preset")] {
        store
            .save(
                &SessionRef::new("thalamus-harness", "opencode2", session),
                &crate::store::Durable {
                    preset: Some(preset.into()),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    context.execute_batch(&format!(
        "UPDATE replica_state SET stream_seq = 42 WHERE id = 1;
         UPDATE memories SET global_id = 'portable.m2', revision = 4 WHERE id =
              (SELECT MIN(id) FROM memories WHERE level = 'project' AND owner_id = '{PROJECT}');
         INSERT INTO replica_ids(kind, global_id, local_id, revision, seq)
             SELECT 'memory', global_id, id, revision, 42 FROM memories WHERE global_id = 'portable.m2';
         DELETE FROM replica_outbox WHERE kind = 'memory' AND local_id =
             (SELECT id FROM memories WHERE global_id = 'portable.m2');
         INSERT INTO session_projects(session_id, harness, project_path, updated_at) VALUES
             ('s', 'opencode2', '{PROJECT}', 1), ('legacy', 'opencode', '{PROJECT}', 1),
             ('s-worker', 'opencode2', '{PROJECT}', 1), ('s-reader', 'pi', '{PROJECT}', 1),
             ('quick', 'opencode2', '{PROJECT}', 1), ('unknown', 'opencode2', '{PROJECT}', 1),
             ('quick-marker-only', 'opencode2', '{PROJECT}', 1),
             ('outside', 'pi', 'pj-outside', 1);
         INSERT INTO session_meta (harness, session_id, is_subagent) VALUES
             ('opencode2', 'quick-marker-only', {clean_slate}), ('opencode', 'legacy', 1);
         INSERT INTO compartments (session_id, sequence, start_message, end_message,
             start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance,
             created_at, harness)
             SELECT session_id, 1, 1, 1, 'm1', 'm1', 'Earlier work', 'Summary', 'detail', 'short',
                    'tiny', 'cue', 70, 40, harness
               FROM session_projects WHERE project_path = '{PROJECT}' AND session_id <> 's';
         INSERT INTO notes (type, status, content, harness, session_id, project_path, created_at, updated_at)
             SELECT 'session', 'active', 'A note.', harness, session_id, project_path, 1, 1
               FROM session_projects WHERE project_path = '{PROJECT}' AND session_id <> 's';
         INSERT INTO primers(project_path, question, answer, created_at, updated_at, last_observed_at)
             VALUES ('{PROJECT}', 'How?', 'Like this.', 1, 1, 1);",
        clean_slate = crate::preset::HistorySource::CleanSlate.column_value(),
    )).unwrap();
    fixture
}

async fn desktop(handler: &Handler) -> AppCaller {
    bound_caller(
        handler,
        operator_app_tests::with_desktop_stamp(bind(internal(), Principal::Direct, DESKTOP)),
    )
    .await
}

async fn review_reply(handler: &Handler, caller: &AppCaller, project: &str) -> Value {
    reply(
        handler,
        caller,
        &json!({"method": REVIEW, "params": {"project_id": project}}),
    )
    .await
}

fn group<'a>(result: &'a Value, id: &str) -> &'a Value {
    result["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["group"] == id)
        .unwrap()
}

#[tokio::test]
async fn removal_review_splits_global_ids_and_digests_settled_shared_content() {
    let fixture = removal_fixture();
    let handler = removal_handler(&fixture, State::On);
    let caller = desktop(&handler).await;
    let first = review_reply(&handler, &caller, PROJECT).await;
    let result = &first["result"];
    assert_eq!(result["sharing"], "on");
    let shared = group(result, "memories_shared");
    assert_eq!(shared["counts"]["memories"], 1);
    assert_eq!(shared["shared_view"]["synced_through"], 42);
    assert!(
        group(result, "memories_local")["counts"]["memories"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(group(result, "answers_shared")["shared_view"]["count"], 0);
    assert_eq!(group(result, "answers_local")["counts"]["answers"], 1);
    let before = &shared["shared_view"]["ids_digest"];
    assert_eq!(before.as_str().unwrap().len(), 64);
    let identical = review_reply(&handler, &caller, PROJECT).await;
    assert_eq!(
        group(&identical["result"], "memories_shared")["shared_view"]["ids_digest"],
        *before
    );
    assert_ne!(
        identical["result"]["review_digest"],
        result["review_digest"]
    );
    fixture
        .context()
        .execute(
            "UPDATE memories SET revision = 5 WHERE global_id = 'portable.m2'",
            [],
        )
        .unwrap();
    let changed = review_reply(&handler, &caller, PROJECT).await;
    assert_eq!(
        group(&changed["result"], "memories_shared")["shared_view"]["ids_digest"],
        *before
    );
    fixture
        .context()
        .execute(
            "UPDATE memories SET content = 'Changed locally' WHERE global_id = 'portable.m2'",
            [],
        )
        .unwrap();
    let unsettled = review_reply(&handler, &caller, PROJECT).await;
    let shared = group(&unsettled["result"], "memories_shared");
    assert_eq!(shared["shared_view"]["count"], 0);
    assert_eq!(shared["counts"]["not_synced"], 1);
    let empty = review_reply(&handler, &caller, NEVER_SEEN).await;
    let empty = &empty["result"];
    assert_eq!(empty["groups"].as_array().unwrap().len(), 2);
    for shared in ["memories_shared", "answers_shared"] {
        assert_eq!(group(empty, shared)["shared_view"]["count"], 0);
    }
}

#[tokio::test]
async fn removal_review_uses_the_durable_stage_and_not_the_abandoned_outbox() {
    use mc_db::shared_changes::test_support::TransitionHub;
    use mc_db::shared_store::change_over::{begin, convert_with_policy, finish, OldStream};

    let fixture = removal_fixture();
    let context = fixture.context();
    context
        .execute_batch(&format!(
            "DELETE FROM memories WHERE level = 'project' AND owner_id = '{PROJECT}'
           AND global_id IS NOT 'portable.m2';
         DELETE FROM memory_observations WHERE project_id = '{PROJECT}';
         DELETE FROM primers WHERE project_path = '{PROJECT}';"
        ))
        .unwrap();
    let handler = removal_handler(&fixture, State::On);
    let caller = desktop(&handler).await;
    let check = |reply: &Value, count: u64| {
        let group = group(&reply["result"], "memories_shared");
        assert_eq!(group["shared_view"]["count"], count, "{reply}");
    };
    check(&review_reply(&handler, &caller, PROJECT).await, 1);
    let db = Arc::new(
        crate::context_db::ContextDb::open(&fixture.dir.path().join("context.db")).unwrap(),
    );
    begin(
        &db,
        OldStream {
            last_seq: 42,
            gap: false,
        },
    )
    .unwrap();
    let converting = review_reply(&handler, &caller, PROJECT).await;
    check(&converting, 0);
    assert_eq!(
        group(&converting["result"], "memories_shared")["counts"]["not_synced"],
        1
    );
    while !convert_with_policy(&db, 100, Some(&|_, _| Ok(true)))
        .unwrap()
        .finished
    {}
    assert!(finish(&db).unwrap().is_some());
    check(&review_reply(&handler, &caller, PROJECT).await, 0);
    let mut hub = TransitionHub::new(1);
    hub.join(db, COMPUTER.to_owned());
    hub.rest();

    context.execute_batch("UPDATE replica_ids SET seq = NULL WHERE global_id = 'portable.m2';
        INSERT INTO replica_outbox(kind, local_id, global_id, revision, base_revision, change, created_at, actor, state)
            SELECT 'memory', id, global_id, 99, 98, 'update', 1, 'fixture', 'pending' FROM memories WHERE global_id = 'portable.m2';").unwrap();
    check(&review_reply(&handler, &caller, PROJECT).await, 1);

    for (condition, undo) in [
        ("UPDATE replica_ids SET deleted_at = 1 WHERE global_id = 'portable.m2'", "UPDATE replica_ids SET deleted_at = NULL WHERE global_id = 'portable.m2'"),
        ("UPDATE replica_ids SET local_id = NULL WHERE global_id = 'portable.m2'", "UPDATE replica_ids SET local_id = (SELECT id FROM memories WHERE global_id = 'portable.m2') WHERE global_id = 'portable.m2'"),
        ("UPDATE shared_rows SET credit_number = NULL, credit_file = NULL WHERE id = 'portable.m2'", "UPDATE shared_rows SET credit_file = 'test-credit' WHERE id = 'portable.m2'"),
        ("UPDATE shared_rows SET private_rank = shared_rank, private_body = shared_body WHERE id = 'portable.m2'", "UPDATE shared_rows SET private_rank = NULL, private_body = NULL WHERE id = 'portable.m2'"),
        ("UPDATE shared_rows SET oversize_rank = shared_rank WHERE id = 'portable.m2'", "UPDATE shared_rows SET oversize_rank = NULL WHERE id = 'portable.m2'"),
        ("UPDATE shared_rows SET undisplayed_rank = shared_rank WHERE id = 'portable.m2'", "UPDATE shared_rows SET undisplayed_rank = NULL WHERE id = 'portable.m2'"),
        ("INSERT INTO replica_pending_links (kind, local_id, field, target_global_id) SELECT 'memory', id, 'merged_from', 'missing-target' FROM memories WHERE global_id = 'portable.m2'", "DELETE FROM replica_pending_links WHERE target_global_id = 'missing-target'"),
    ] {
        context.execute_batch(condition).unwrap();
        check(&review_reply(&handler, &caller, PROJECT).await, 0);
        context.execute_batch(undo).unwrap();
        check(&review_reply(&handler, &caller, PROJECT).await, 1);
    }
    context
        .execute_batch(
            "UPDATE memories SET content = 'One more edit' WHERE global_id = 'portable.m2'",
        )
        .unwrap();
    check(&review_reply(&handler, &caller, PROJECT).await, 0);

    // Keep the display row and its mapping while replacing only the
    // credited version. A reviewed removal needs an actual shared body.
    use mc_share::store::{Credit, Store as _, Update};
    context
        .execute_batch("DELETE FROM shared_changes WHERE global_id = 'portable.m2'")
        .unwrap();
    let db = Arc::new(
        crate::context_db::ContextDb::open(&fixture.dir.path().join("context.db")).unwrap(),
    );
    let mut store = mc_db::shared_store::SqliteStore::new(db);
    store
        .apply(Update::Merge {
            source: Some(Credit::File("test-tombstone".into())),
            versions: vec![mc_share::Version::deleted("portable.m2".into())],
            carried: vec![],
        })
        .unwrap();
    assert_eq!(
        context
            .query_row(
                "SELECT count(*) FROM memories WHERE global_id = 'portable.m2'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    check(&review_reply(&handler, &caller, PROJECT).await, 0);
}

#[tokio::test]
async fn removal_review_lists_and_keeps_only_head_and_presetless_chats() {
    let fixture = removal_fixture();
    let handler = removal_handler(&fixture, State::On);
    let caller = desktop(&handler).await;
    let answer = review_reply(&handler, &caller, PROJECT).await;
    assert_eq!(
        group(&answer["result"], "chats")["chats"],
        json!([
            {"harness":"opencode", "session_id":"legacy"},
            {"harness":"opencode2", "session_id":"s", "runner":"thalamus-harness"}
        ])
    );
    assert_eq!(
        group(&answer["result"], "chats")["counts"],
        json!({"chats": 2, "summaries": 2, "notes_in_chats": 3})
    );

    let kept: String = fixture
        .context()
        .query_row(
            "SELECT groups_json FROM project_removal_reviews WHERE review_digest = ?1",
            [answer["result"]["review_digest"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    let kept = json!({"groups": serde_json::from_str::<Value>(&kept).unwrap()});
    let chats = group(&kept, "chats")["chats"].as_array().unwrap();
    let ids = |chat: &Value, kind: &str| {
        chat["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["kind"] == kind)
            .map(|item| item["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&chats[0], "compartment_history_versions"),
        [json!("legacy")]
    );
    assert_eq!(ids(&chats[1], "compartment_history_versions"), [json!("s")]);
    assert_eq!(
        ids(&chats[1], "sessions"),
        [json!(["thalamus-harness", "opencode2", "s"])]
    );
}

#[tokio::test]
async fn removal_review_off_and_store_changes_only_the_kept_review() {
    fn snapshot(conn: &rusqlite::Connection) -> BTreeMap<String, Vec<String>> {
        let names = conn.prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name <> 'project_removal_reviews'").unwrap()
            .query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        names
            .into_iter()
            .map(|name| {
                let mut rows = conn.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
                let columns = rows.column_count();
                let mut values = rows
                    .query_map([], |row| {
                        (0..columns)
                            .map(|i| row.get::<_, rusqlite::types::Value>(i))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .unwrap()
                    .map(|row| format!("{:?}", row.unwrap()))
                    .collect::<Vec<_>>();
                values.sort_unstable();
                (name, values)
            })
            .collect()
    }

    let fixture = removal_fixture();
    let handler = removal_handler(&fixture, State::Disabled);
    let caller = desktop(&handler).await;
    let context = fixture.context();
    let sessions = rusqlite::Connection::open(fixture.dir.path().join("sessions.db")).unwrap();
    let before = (snapshot(&context), snapshot(&sessions));
    let answer = review_reply(&handler, &caller, PROJECT).await;
    let result = &answer["result"];
    assert_eq!(result["sharing"], "off");
    assert_eq!(result["computer"], COMPUTER);
    assert_eq!(result["expires_at_ms"], NOW + DAYS_30);
    assert!(result["groups"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| !row["group"].as_str().unwrap().ends_with("_shared")));
    let kept: i64 = context
        .query_row("SELECT count(*) FROM project_removal_reviews", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(kept, 1);
    assert_eq!(before, (snapshot(&context), snapshot(&sessions)));
    let empty = review_reply(&handler, &caller, NEVER_SEEN).await;
    assert_eq!(empty["result"]["groups"], json!([]));
}

#[tokio::test]
async fn removal_review_refuses_malformed_project_id_and_wrong_caller() {
    let fixture = removal_fixture();
    let handler = removal_handler(&fixture, State::Disabled);
    let caller = desktop(&handler).await;
    let request =
        serde_json::to_vec(&json!({"method":REVIEW,"params":{"project_id":"pj-"}})).unwrap();
    let Err(invalid) = handler.app_dispatch(&request, &caller).await else {
        panic!("malformed project id accepted")
    };
    assert_eq!(invalid.code, "invalid_params");
    assert_eq!(invalid.detail, Some(json!({"field": "project_id"})));
    let phone = bound_caller(&handler, bind(management(), callosum(), PHONE)).await;
    let Err(forbidden) = handler.app_dispatch(&request, &phone).await else {
        panic!("phone accepted")
    };
    assert_eq!(forbidden.code, "unknown_method");
}

#[tokio::test]
async fn removal_status_without_receipt_does_not_invent_groups() {
    let fixture = removal_fixture();
    let handler = removal_handler(&fixture, State::Disabled);
    let caller = desktop(&handler).await;
    let answer = reply(
        &handler,
        &caller,
        &json!({"method":STATUS,"params":{"removal_id":"other-id"}}),
    )
    .await;
    assert_eq!(
        answer["result"],
        json!({"removal_id":"other-id", "computer":COMPUTER,"receipt":"none","groups":[]})
    );
}

fn add_receipt(handler: &Handler, removal_id: &str, digest: &str, computer: &str) {
    handler
        .removal_inputs
        .as_ref()
        .unwrap()
        .receipts
        .lock()
        .unwrap()
        .insert(
            removal_id.into(),
            vec![ReceiptEntry {
                component: "magic-context".into(),
                shared_with: Vec::new(),
                computer: computer.into(),
                review_digest: digest.into(),
                groups: vec![Selection {
                    group: "memories_local".into(),
                    scope: Scope::ThisComputer,
                }],
            }],
        );
}

async fn status_reply(handler: &Handler, caller: &AppCaller, id: &str) -> Value {
    reply(
        handler,
        caller,
        &json!({"method":STATUS,"params":{"removal_id":id}}),
    )
    .await
}

#[tokio::test]
async fn removal_status_expiry_is_fixed_and_sweep_erases_items_then_digest() {
    let fixture = removal_fixture();
    let handler = removal_handler(&fixture, State::Disabled);
    let caller = desktop(&handler).await;
    let first = review_reply(&handler, &caller, PROJECT).await;
    let digest = first["result"]["review_digest"].as_str().unwrap();
    let expires = NOW + DAYS_30;
    assert_eq!(first["result"]["expires_at_ms"], expires);
    add_receipt(&handler, "known-id", digest, COMPUTER);
    add_receipt(&handler, "missing-id", "another-review", COMPUTER);
    add_receipt(
        &handler,
        "for-another-computer",
        digest,
        "ffffffffffffffffffffffffffffffff",
    );
    let now = &handler.removal_inputs.as_ref().unwrap().now;
    let conn = fixture.context();
    let pending =
        |state: &str| json!({"group":"memories_local","scope":"this_computer","status":state});

    now.store(expires - 1, Ordering::Relaxed);
    assert_eq!(
        status_reply(&handler, &caller, "known-id").await["result"]["groups"],
        json!([pending("pending")])
    );
    assert_eq!(
        status_reply(&handler, &caller, "missing-id").await["result"]["groups"],
        json!([pending("not_reviewed_here")])
    );
    assert_eq!(
        status_reply(&handler, &caller, "for-another-computer").await["result"],
        json!({"removal_id":"for-another-computer", "computer":COMPUTER,"receipt":"known","groups":[]})
    );
    let kept = || {
        conn.query_row("SELECT expires_at_ms, groups_json FROM project_removal_reviews WHERE review_digest = ?1", [digest], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))).unwrap()
    };
    assert_eq!(kept().0, expires);
    assert!(kept().1.is_some());

    now.store(expires, Ordering::Relaxed);
    assert_eq!(
        status_reply(&handler, &caller, "known-id").await["result"]["groups"],
        json!([pending("review_expired")])
    );
    assert_eq!(kept(), (expires, None));
    let later = review_reply(&handler, &caller, PROJECT).await;
    assert_ne!(later["result"]["review_digest"], digest);
    assert_eq!(
        status_reply(&handler, &caller, "known-id").await["result"]["groups"],
        json!([pending("review_expired")])
    );

    now.store(expires + 3 * DAYS_30, Ordering::Relaxed);
    assert_eq!(
        status_reply(&handler, &caller, "known-id").await["result"]["groups"],
        json!([pending("not_reviewed_here")])
    );
    let found: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM project_removal_reviews WHERE review_digest = ?1)",
            [digest],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!found);
}

#[tokio::test]
async fn removal_handler_samples() {
    let Some(output) = std::env::var_os("MC_REMOVAL_SAMPLES") else {
        return;
    };
    let output = std::path::PathBuf::from(output);
    fs::create_dir_all(&output).unwrap();
    let mut files = BTreeMap::new();
    let fixture = removal_fixture();
    let handler = removal_handler(&fixture, State::On);
    let caller = desktop(&handler).await;
    let on = review_reply(&handler, &caller, PROJECT).await;
    assert_eq!(on["result"]["groups"].as_array().unwrap().len(), 7);
    files.insert("review-sharing-on.json", on);

    handler.module.set_test_removal_sharing(State::Disabled);
    let off = review_reply(&handler, &caller, PROJECT).await;
    let digest = off["result"]["review_digest"].as_str().unwrap();
    add_receipt(&handler, "sample-pending", digest, COMPUTER);
    add_receipt(
        &handler,
        "sample-not-reviewed-here",
        &"0".repeat(64),
        COMPUTER,
    );
    files.insert(
        "status-pending.json",
        status_reply(&handler, &caller, "sample-pending").await,
    );
    files.insert(
        "status-not-reviewed-here.json",
        status_reply(&handler, &caller, "sample-not-reviewed-here").await,
    );
    files.insert(
        "status-no-receipt.json",
        status_reply(&handler, &caller, "sample-no-receipt").await,
    );
    files.insert("review-sharing-off.json", off);
    files.insert(
        "review-empty.json",
        review_reply(&handler, &caller, NEVER_SEEN).await,
    );

    handler
        .removal_inputs
        .as_ref()
        .unwrap()
        .now
        .store(NOW + DAYS_30, Ordering::Relaxed);
    files.insert(
        "status-review-expired.json",
        status_reply(&handler, &caller, "sample-pending").await,
    );
    let fixture = removal_fixture();
    let handler = removal_handler(&fixture, State::Disabled);
    let caller = desktop(&handler).await;
    let reviewed = review_reply(&handler, &caller, PROJECT).await;
    for (id, selected, sample) in [
        (
            "11111111111111111111111111111111",
            vec!["answers_local"],
            "status-done.json",
        ),
        (
            "22222222222222222222222222222222",
            vec!["memories_local"],
            "status-partly-kept.json",
        ),
        (
            "33333333333333333333333333333333",
            vec!["answers_local", "invalid"],
            "status-mismatch.json",
        ),
    ] {
        use crate::app_read::project_removal::{local, receipt};
        let expected = match sample {
            "status-mismatch.json" => "review_mismatch",
            _ => "done",
        };
        let digest = reviewed["result"]["review_digest"].as_str().unwrap();
        let owner = receipt::Owner {
            module: crate::MODULE_ID.into(),
            computer: COMPUTER.into(),
            scope: Scope::ThisComputer,
            review_digest: digest.into(),
            selected: selected.iter().map(|one| (*one).into()).collect(),
            shared_with: None,
        };
        let receipt = receipt::Receipt {
            removal_id: id.into(),
            project_id: PROJECT.into(),
            removed_at_ms: NOW + 1,
            owners: vec![owner],
        };
        if sample == "status-partly-kept.json" {
            fixture
                .context()
                .execute(
                    "UPDATE memories SET content = content || ' (changed)' WHERE id = (
                     SELECT min(id) FROM memories WHERE owner_id = ?1 AND global_id IS NULL)",
                    [PROJECT],
                )
                .unwrap();
        }
        let db =
            crate::context_db::ContextDb::open(&fixture.dir.path().join("context.db")).unwrap();
        local::apply_with_sharing(&db, &receipt, COMPUTER, NOW + 1, || false).unwrap();
        handler
            .removal_inputs
            .as_ref()
            .unwrap()
            .receipts
            .lock()
            .unwrap()
            .insert(
                id.into(),
                vec![ReceiptEntry {
                    component: crate::MODULE_ID.into(),
                    computer: COMPUTER.into(),
                    review_digest: digest.into(),
                    shared_with: Vec::new(),
                    groups: selected
                        .into_iter()
                        .map(|group| Selection {
                            group: group.into(),
                            scope: Scope::ThisComputer,
                        })
                        .collect(),
                }],
            );
        let reply = status_reply(&handler, &caller, id).await;
        assert_eq!(reply["result"]["groups"][0]["status"], expected);
        files.insert(sample, reply);
    }
    let id = "44444444444444444444444444444444";
    let digest = reviewed["result"]["review_digest"].as_str().unwrap();
    fixture.context().execute_batch(&format!(
        "INSERT INTO project_removal_groups (removal_id, computer, group_id, scope, state, deleted, kept_changed)
         VALUES ('{id}', '{COMPUTER}', 'memories_shared', 'all_computers', 'done', 2, 1);
         INSERT INTO project_removal_tombstones (removal_id, computer, global_id, row_kind, subject, state)
         VALUES ('{id}','{COMPUTER}','sample.m1','memory','sample','sent'),
                ('{id}','{COMPUTER}','sample.m2','memory','sample','abandoned');"
    )).unwrap();
    handler
        .removal_inputs
        .as_ref()
        .unwrap()
        .receipts
        .lock()
        .unwrap()
        .insert(
            id.into(),
            vec![ReceiptEntry {
                component: crate::MODULE_ID.into(),
                computer: COMPUTER.into(),
                review_digest: digest.into(),
                shared_with: vec![COMPUTER.into(), "ffffffffffffffffffffffffffffffff".into()],
                groups: vec![Selection {
                    group: "memories_shared".into(),
                    scope: Scope::AllComputers,
                }],
            }],
        );
    let reply = status_reply(&handler, &caller, id).await;
    assert_eq!(
        reply["result"]["groups"],
        json!([{"group":"memories_shared", "scope":"all_computers",
        "status":"done", "deleted":2, "kept_changed":1, "tombstones_sent":1, "not_sent":1}])
    );
    files.insert("status-not-sent.json", reply);
    // Another computer issued this removal; the shared group covers this one,
    // whose tombstones have arrived.
    let id = "55555555555555555555555555555555";
    fixture.context().execute_batch(&format!(
        "INSERT INTO project_removal_tombstones (removal_id, computer, global_id, row_kind, subject, state)
         VALUES ('{id}','{COMPUTER}','sample.r1','memory','sample','applied'),
                ('{id}','{COMPUTER}','sample.r2','memory','sample','applied'),
                ('{id}','{COMPUTER}','sample.r3','observation','sample','kept');"
    )).unwrap();
    handler
        .removal_inputs
        .as_ref()
        .unwrap()
        .receipts
        .lock()
        .unwrap()
        .insert(
            id.into(),
            vec![ReceiptEntry {
                component: crate::MODULE_ID.into(),
                computer: "ffffffffffffffffffffffffffffffff".into(),
                review_digest: digest.into(),
                shared_with: vec!["ffffffffffffffffffffffffffffffff".into(), COMPUTER.into()],
                groups: vec![Selection {
                    group: "memories_shared".into(),
                    scope: Scope::AllComputers,
                }],
            }],
        );
    let reply = status_reply(&handler, &caller, id).await;
    assert_eq!(
        reply["result"]["groups"],
        json!([{"group":"memories_shared", "scope":"all_computers",
        "status":"received", "deleted":2, "kept_changed":1}])
    );
    files.insert("status-received.json", reply);
    let phone = bound_caller(&handler, bind(management(), callosum(), PHONE)).await;
    for (name, caller, project) in [
        ("review-malformed-project-id.json", &caller, "pj-"),
        ("review-wrong-caller.json", &phone, PROJECT),
    ] {
        let body =
            serde_json::to_vec(&json!({"method":REVIEW,"params":{"project_id":project}})).unwrap();
        let Err(refusal) = handler.app_dispatch(&body, caller).await else {
            panic!("expected a refusal")
        };
        files.insert(name, json!(refusal));
    }
    let mut checksums = String::new();
    for (filename, reply) in files {
        let bytes = format!("{}\n", serde_json::to_string_pretty(&reply).unwrap());
        checksums.push_str(&format!(
            "{:x}  {filename}\n",
            Sha256::digest(bytes.as_bytes())
        ));
        fs::write(output.join(filename), bytes).unwrap();
    }
    fs::write(output.join("SHA256SUMS"), checksums).unwrap();
}
