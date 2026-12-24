use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use cortexkit_role_compaction::{read::SessionRef, view::View, wire::Refusal};
use mc_module::context_db::open_connection;
use mc_module::{
    agent_data::Journal,
    context_db::ContextDb,
    import::{
        list::{ImportList, ListNewest},
        run::{recover, FirstView, RunEngine, RunList, ViewInputs},
        wire::RunParams,
    },
    move_renumber::HostMessage,
    store::{Durable, Store},
};
use rusqlite::{params, Connection};
use serde_json::json;
use sha2::{Digest, Sha256};

const ROWS: u64 = 205;
const CHILD_ROOT: &str = "MC_IMPORT_RUN_CHILD_ROOT";
const INTERRUPTED: i32 = 86;

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        seed_schema(&root.path().join("mc.db"));
        drop(ContextDb::open(&root.path().join("mc.db")).unwrap());
        drop(Store::open(&root.path().join("sessions.db")).unwrap());
        Self { root }
    }

    fn engine(&self) -> Arc<RunEngine> {
        engine(self.root.path())
    }

    fn db(&self) -> Connection {
        open_connection(&self.root.path().join("mc.db"), Default::default()).unwrap()
    }

    fn sessions(&self) -> Connection {
        Connection::open(self.root.path().join("sessions.db")).unwrap()
    }

    fn interrupt(&self) {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "interrupted_run_child",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_ROOT, self.root.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(INTERRUPTED));
    }

    fn seed_legacy(&self) {
        let db = seed_schema(&self.root.path().join("context.db"));
        for i in 1..=ROWS {
            db.execute(
                "INSERT INTO tags(id, session_id, harness, tag_number, type, message_id)
                VALUES (?1,'old','opencode2',?1,'text',?2)",
                params![i as i64, format!("m{i}:p0")],
            )
            .unwrap();
        }
    }
}

fn seed_schema(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(&include_str!("../testdata/context-schema.sql").replace(":applied_at", "0"))
        .unwrap();
    db
}

fn engine(root: &Path) -> Arc<RunEngine> {
    Arc::new(RunEngine {
        old_store_path: root.join("context.db"),
        module: Arc::new(ContextDb::open(&root.join("mc.db")).unwrap()),
        session_store: root.join("sessions.db"),
        journal: Arc::new(Journal::in_memory()),
        copies: Default::default(),
    })
}

fn request() -> RunParams {
    serde_json::from_value(json!({
        "import_id":"original", "project_id":"project", "agent_id":"agent",
        "source":{"harness":"opencode2","session":"old"},
        "destination":{"harness":"pi","session":"target","runner":"thalamus","session_ref":"opaque"},
        "list":{"served_by":"destination","id":"list","messages":ROWS,"bytes":0,"sha256":"0".repeat(64)},
        "floor":1000,
    })).unwrap()
}

fn digest(request: &RunParams) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&("import.run", request)).unwrap())
    )
}

fn list() -> RunList {
    let messages: Vec<HostMessage> = (1..=ROWS)
        .map(|i| {
            serde_json::from_value(json!({
                "mid":format!("m{i}"), "entry":i, "parts":[{"part":format!("p{i}"),"kind":"text"}],
                "numbers":[{"part":0,"number":1000+i}],
            }))
            .unwrap()
        })
        .collect();
    RunList {
        list: ImportList {
            newest: Some(ListNewest {
                ordinal: ROWS,
                mid: format!("m{ROWS}"),
                digest: None,
            }),
            messages,
            tag_floor: None,
        },
        opencode_db: None,
    }
}

fn view(_: ViewInputs<'_>) -> Result<FirstView, Refusal> {
    Ok(FirstView {
        view: View::seal(1, vec![]),
        durable: Durable {
            version: 1,
            ..Default::default()
        },
        queued_drops_applied: 0,
    })
}

async fn run(engine: &Arc<RunEngine>, request: RunParams) -> Result<Vec<u8>, Refusal> {
    let hash = digest(&request);
    engine
        .run(request, hash, || async { Ok(list()) }, view)
        .await
}

async fn replay(engine: &Arc<RunEngine>, request: RunParams) -> Result<Vec<u8>, Refusal> {
    let hash = digest(&request);
    engine
        .run(
            request,
            hash,
            || async { panic!("a stored receipt must not read the list") },
            |_| panic!("a stored receipt must not rebuild the view"),
        )
        .await
}

fn restart(engine: &RunEngine) -> Vec<Refusal> {
    let store = Store::open(&engine.session_store).unwrap();
    engine
        .module
        .with_connection(|db| recover(db, Some(&store), &engine.journal))
        .unwrap()
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn partial_tags(fixture: &Fixture) -> Vec<(String, i64, String)> {
    fixture.db().prepare("SELECT message_id,tag_number,status FROM tags WHERE session_id='target' ORDER BY tag_number")
        .unwrap().query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

fn held(engine: &RunEngine, harness: &str, session: &str) -> bool {
    engine
        .journal
        .gate()
        .check_any_runner(harness, session)
        .is_err()
}

#[ignore = "spawned by the restart tests with a private temporary store"]
#[tokio::test]
async fn interrupted_run_child() {
    let root = PathBuf::from(std::env::var_os(CHILD_ROOT).expect("interrupted run fixture"));
    let error = run(&engine(&root), request()).await.unwrap_err();
    assert!(error.message.contains("test interruption"), "{error:?}");
    // Drop no process-owned state; the parent can recover only what committed.
    std::process::exit(INTERRUPTED);
}

#[tokio::test]
async fn interrupted_batch_replays_same_or_new_key_without_duplicate_payload() {
    let baseline = Fixture::new();
    baseline.seed_legacy();
    let expected = run(&baseline.engine(), request()).await.unwrap();
    let expected_tags = partial_tags(&baseline);
    assert_eq!(expected_tags.len(), ROWS as usize);

    for key in ["original", "replacement"] {
        let fixture = Fixture::new();
        fixture.seed_legacy();
        fixture
            .db()
            .execute_batch(
                "CREATE TRIGGER stop_import BEFORE INSERT ON tags
          WHEN new.session_id='target' AND (SELECT count(*) FROM tags WHERE session_id='target')=100
          BEGIN SELECT RAISE(ABORT, 'test interruption after a committed batch'); END;",
            )
            .unwrap();
        fixture.interrupt();
        assert_eq!(partial_tags(&fixture).len(), 100);
        assert_eq!(count(&fixture.db(), "SELECT count(*) FROM mc_import_records WHERE state='in_progress' AND request_digest IS NULL"), 1);
        fixture
            .db()
            .execute_batch("DROP TRIGGER stop_import")
            .unwrap();
        let recovered = fixture.engine();
        assert!(restart(&recovered).is_empty());
        assert!(held(&recovered, "opencode2", "old"));
        assert!(held(&recovered, "opencode2", "target"));

        let mut retry = request();
        retry.import_id = key.into();
        assert_eq!(run(&recovered, retry).await.unwrap(), expected);
        assert_eq!(partial_tags(&fixture), expected_tags);
        assert_eq!(
            count(&fixture.sessions(), "SELECT count(*) FROM sessions"),
            1
        );
        assert!(!held(&recovered, "pi", "target"));
    }
}

#[tokio::test]
async fn restart_after_state_save_replays_exact_receipt_without_list() {
    let fixture = Fixture::new();
    fixture
        .db()
        .execute_batch(
            "CREATE TRIGGER stop_import BEFORE UPDATE OF state ON mc_import_records
       WHEN new.state='done' BEGIN SELECT RAISE(ABORT, 'test interruption after state save'); END;",
        )
        .unwrap();
    fixture.interrupt();
    let stored: Vec<u8> = fixture
        .db()
        .query_row(
            "SELECT reply FROM mc_import_records WHERE state='finishing'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count(&fixture.sessions(), "SELECT count(*) FROM sessions WHERE runner='thalamus' AND harness='pi' AND session='target'"), 1);
    fixture
        .db()
        .execute_batch("DROP TRIGGER stop_import")
        .unwrap();
    let engine = fixture.engine();
    assert!(restart(&engine).is_empty());
    assert_eq!(replay(&engine, request()).await.unwrap(), stored);
    assert_eq!(count(&fixture.db(), "SELECT count(*) FROM mc_import_records WHERE state='done' AND durable IS NULL AND reply IS NULL AND request_digest IS NULL"), 1);
    assert_eq!(
        count(&fixture.sessions(), "SELECT count(*) FROM sessions"),
        1
    );
    assert!(!held(&engine, "pi", "target"));

    let mut different_key = request();
    different_key.import_id = "other".into();
    let already = replay(&engine, different_key).await.unwrap_err();
    assert_eq!(already.code, "already_imported");
    assert_eq!(
        already.detail,
        Some(json!({"import_id":"original", "agent_id":"agent", "session_ref":"opaque"}))
    );
    let mut different_body = request();
    different_body.floor += 1;
    assert_eq!(
        replay(&engine, different_body).await.unwrap_err().code,
        "request_conflict"
    );
}

#[tokio::test]
async fn takeover_holds_old_and_new_targets_and_validation_cannot_clear_partial_rows() {
    let fixture = Fixture::new();
    fixture.db().execute_batch("INSERT INTO mc_import_records(source_harness,source_session,
        destination_harness,destination_session,destination_runner,state,import_id)
        VALUES ('opencode2','old','pi','target','thalamus','in_progress','prior');
        INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('target','pi','project',1);").unwrap();
    let engine = fixture.engine();
    assert!(restart(&engine).is_empty());

    let mut takeover = request();
    takeover.destination.session = "other".into();
    takeover.import_id = "first poll wins".into();
    takeover.floor += 1;
    let hash = digest(&takeover);
    let (begin, started) = tokio::sync::oneshot::channel();
    let (release, proceed) = tokio::sync::oneshot::channel();
    let work = tokio::spawn({
        let engine = engine.clone();
        async move {
            engine
                .run(
                    takeover,
                    hash,
                    || async {
                        begin.send(()).unwrap();
                        proceed.await.unwrap();
                        Ok(list())
                    },
                    view,
                )
                .await
        }
    });
    started.await.unwrap();
    assert!(held(&engine, "pi", "target"));
    assert!(held(&engine, "opencode2", "other"));
    assert!(held(&engine, "opencode2", "old"));
    let mut competing = request();
    competing.import_id = "late poll".into();
    competing.destination.session = "third".into();
    assert_eq!(
        replay(&engine, competing).await.unwrap_err().code,
        "chat_held"
    );
    let mut cross_harness = request();
    cross_harness.source.session = "unrelated".into();
    cross_harness.destination.harness = "opencode2".into();
    cross_harness.destination.session = "other".into();
    assert_eq!(
        replay(&engine, cross_harness).await.unwrap_err().code,
        "chat_held"
    );
    release.send(()).unwrap();
    assert_eq!(work.await.unwrap().unwrap_err().code, "numbers_mismatch");
    assert_eq!(
        count(
            &fixture.db(),
            "SELECT count(*) FROM session_projects WHERE session_id='target'"
        ),
        1
    );
    assert_eq!(count(&fixture.db(), "SELECT count(*) FROM mc_import_records WHERE state='in_progress' AND destination_session='target' AND import_id='prior'"), 1);
    assert!(held(&engine, "pi", "target"));
    assert!(!held(&engine, "opencode2", "other"));

    let mut succeeding = request();
    succeeding.destination.session = "other".into();
    let _: Vec<u8> = run(&engine, succeeding).await.unwrap();
    assert_eq!(
        count(
            &fixture.db(),
            "SELECT count(*) FROM session_projects WHERE session_id='target'"
        ),
        0
    );
    assert!(!held(&engine, "pi", "target"));
}

#[tokio::test]
async fn any_harness_state_or_context_rows_refuse_before_the_first_write() {
    for session_state in [true, false] {
        let fixture = Fixture::new();
        if session_state {
            Store::open(&fixture.root.path().join("sessions.db"))
                .unwrap()
                .save(
                    &SessionRef::new("runner", "opencode2", "target"),
                    &Durable::default(),
                )
                .unwrap();
        } else {
            fixture
                .db()
                .execute_batch(
                    "INSERT INTO session_projects(session_id,harness,project_path,updated_at)
                VALUES ('target','opencode2','existing project',1);",
                )
                .unwrap();
        }
        assert_eq!(
            run(&fixture.engine(), request()).await.unwrap_err().code,
            "target_exists"
        );
        assert_eq!(
            count(&fixture.db(), "SELECT count(*) FROM mc_import_records"),
            0
        );
        assert_eq!(
            count(
                &fixture.db(),
                "SELECT count(*) FROM session_projects WHERE harness='pi'"
            ),
            0
        );
    }
}

#[tokio::test]
async fn memories_saved_from_the_chat_do_not_make_the_destination_occupied() {
    let fixture = Fixture::new();
    // The project step of the same import copies the chat's memories first,
    // and each keeps the chat as its source.
    fixture
        .db()
        .execute_batch(
            "INSERT INTO memories(level, owner_id, category, origin_category, content, normalized_hash,
                              first_seen_at, created_at, updated_at, last_seen_at, source_session_id)
             VALUES ('project', 'pj-a', 'constraints', 'constraint', 'from the chat', 'from the chat',
                     1, 1, 1, 1, 'target');",
        )
        .unwrap();
    run(&fixture.engine(), request()).await.unwrap();
    assert_eq!(
        count(
            &fixture.db(),
            "SELECT count(*) FROM memories WHERE source_session_id='target'"
        ),
        1
    );
}

#[tokio::test]
async fn durable_destination_claim_blocks_competing_source_even_without_context_rows() {
    let fixture = Fixture::new();
    fixture
        .db()
        .execute_batch(
            "INSERT INTO mc_import_records(source_harness,source_session,
        destination_harness,destination_session,state,import_id)
        VALUES ('pi','other','opencode2','target','in_progress','prior');",
        )
        .unwrap();
    // Admission also checks the store, not just an in-memory hold installed at startup.
    let engine = fixture.engine();
    assert!(!held(&engine, "opencode2", "target"));
    assert_eq!(
        replay(&engine, request()).await.unwrap_err().code,
        "chat_held"
    );
    assert_eq!(
        count(&fixture.db(), "SELECT count(*) FROM session_projects"),
        0
    );
}

#[tokio::test]
async fn a_displaced_save_receipt_leaves_the_record_finishing_and_held() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let params = request();
    let hash = digest(&params);
    let path = engine.session_store.clone();
    let err = engine
        .run(
            params,
            hash,
            || async { Ok(list()) },
            move |inputs| {
                let target = &inputs.request.destination;
                let key = SessionRef::new(&target.runner, &target.harness, &target.session);
                Store::open(&path)
                    .unwrap()
                    .save(
                        &key,
                        &Durable {
                            version: 123,
                            ..Default::default()
                        },
                    )
                    .unwrap();
                view(inputs)
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "target_exists");
    assert!(held(&engine, "opencode2", "target"));
    assert_eq!(count(&fixture.db(), "SELECT count(*) FROM mc_import_records WHERE state='finishing' AND durable IS NOT NULL AND reply IS NOT NULL"), 1);
    assert_eq!(
        count(&fixture.db(), "SELECT count(*) FROM mc_import_replies"),
        0
    );
    assert_eq!(
        count(
            &fixture.sessions(),
            "SELECT json_extract(state,'$.version') FROM sessions"
        ),
        123
    );
}

#[tokio::test]
async fn recovery_does_not_guess_a_missing_destination_runner() {
    let fixture = Fixture::new();
    fixture
        .db()
        .execute_batch(
            "INSERT INTO mc_import_records(source_harness,source_session,
        destination_harness,destination_session,state,import_id)
        VALUES ('opencode2','old','pi','target','finishing','original');",
        )
        .unwrap();
    let engine = fixture.engine();
    let failures = restart(&engine);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].message.contains("no destination runner"));
    assert!(held(&engine, "pi", "target"));
    assert_eq!(
        count(&fixture.sessions(), "SELECT count(*) FROM sessions"),
        0
    );
    assert_eq!(
        count(
            &fixture.db(),
            "SELECT count(*) FROM mc_import_records WHERE state='finishing'"
        ),
        1
    );
}

#[tokio::test]
async fn retirement_precedes_replay_even_when_the_request_also_conflicts() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    run(&engine, request()).await.unwrap();
    engine
        .journal
        .gate()
        .hold_retired("target", mc_module::agent_data::gate::Retired::Deleting);
    let mut conflicting = request();
    conflicting.destination.session = "other".into();
    assert_eq!(
        replay(&engine, conflicting).await.unwrap_err().code,
        "chat_retired"
    );
    assert_eq!(
        replay(&engine, request()).await.unwrap_err().code,
        "chat_retired"
    );
}
