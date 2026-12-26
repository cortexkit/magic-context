use super::*;
use crate::client::ClientError;
use crate::summary::reply_object::tests::Shape as ReplyShape;
use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, ReadPage, ReadRequest, Role};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::{run::FinalMessage, send::SendReply};
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest},
};
use std::sync::Mutex;

#[derive(Clone, Copy)]
enum ReplyMode {
    Valid,
    ScoringOnly,
    Invalid,
    Limit,
    Failed,
    Account,
    Small,
}

struct Runner {
    mode: ReplyMode,
    shape: Option<ReplyShape>,
    selects: Mutex<Vec<SelectRequest>>,
    sends: Mutex<Vec<(SessionRef, SendRequest)>>,
    reports: Mutex<Vec<ReportRequest>>,
    workspace_reads: Mutex<usize>,
}

impl Runner {
    fn new(mode: ReplyMode) -> Self {
        Self {
            mode,
            shape: None,
            selects: Mutex::default(),
            sends: Mutex::default(),
            reports: Mutex::default(),
            workspace_reads: Mutex::default(),
        }
    }
}

fn entries() -> Vec<Entry> {
    (1..=4)
        .map(|id| {
            Entry::new(
                id,
                format!("m{id}"),
                if id % 2 == 0 {
                    Role::Assistant
                } else {
                    Role::User
                },
                0,
                vec![Part::new(
                    format!("p{id}"),
                    PartBody::Text {
                        text: "Run the parser checks before releasing.".into(),
                    },
                )],
            )
        })
        .collect()
}

impl RunnerClient for Runner {
    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        _: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        *self.workspace_reads.lock().unwrap() += 1;
        None
    }
    async fn child_temperature(&self, _: &Child) -> bool {
        true
    }
    async fn child_session_class(&self, _: &Child) -> bool {
        true
    }
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        serde_json::from_value(json!({"entries":entries(),"head":{}}))
            .map_err(|error| ClientError::new(error.to_string()))
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!()
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!()
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        self.sends
            .lock()
            .unwrap()
            .push((child.session.clone(), request));
        match self.mode {
            ReplyMode::Failed => {
                return Err(ClientError::refused(
                    "invalid_params",
                    "fixture failed send",
                ))
            }
            ReplyMode::Account => {
                let mut error =
                    ClientError::refused("account_limit_exhausted", "fixture account limit");
                error.detail = Some(json!({"retry_after_s":60}));
                return Err(error);
            }
            _ => {}
        }
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some("run".into());
        Ok(reply)
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        let mut answer = RunResult::new("run", states::COMPLETED);
        let text = if self.sends.lock().unwrap().len() == 2 {
            json!({"result":{"step":"turn_two","decisions":[],"scores":[]}}).to_string()
        } else if matches!(self.mode, ReplyMode::Invalid) {
            json!({"result":{"step":"turn_one","xml":"<output/>"}}).to_string()
        } else if matches!(self.mode, ReplyMode::ScoringOnly) {
            json!({"result":{"step":"turn_one","xml":concat!(
                "<output><compartments><compartment start=\"1\" end=\"4\" title=\"Checks\">",
                "<p1>Ran parser checks.</p1><p2>Parser checks.</p2><p3>Checks.</p3><p4/></compartment></compartments>",
                "<meta><unprocessed_from>5</unprocessed_from></meta></output>")}}).to_string()
        } else {
            json!({"result":{"step":"turn_one","xml":concat!(
                "<output><compartments><compartment start=\"1\" end=\"4\" title=\"Checks\">",
                "<p1>Ran parser checks.</p1><p2>Parser checks.</p2><p3>Checks.</p3><p4/></compartment></compartments>",
                "<facts><PROJECT_RULES>\n* [at_compartment=1 messages=1] Run parser checks before releasing.\n</PROJECT_RULES></facts>",
                "<meta><unprocessed_from>5</unprocessed_from></meta></output>")}}).to_string()
        };
        if matches!(self.mode, ReplyMode::Limit) {
            answer.finish = Some(Finish::Length);
        }
        answer.final_message = Some(FinalMessage {
            ordinal: 1,
            mid: "answer".into(),
            text: match self.shape {
                Some(shape) => shape.apply(&text),
                None => text,
            },
        });
        Ok(answer)
    }
}

impl Router for Runner {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        let route = RouteRef::new("fixture", "model");
        let runner = RunnerRef::new("runner", route.clone());
        self.selects.lock().unwrap().push(request);
        Ok(SelectAnswer::new(
            "decision",
            route,
            runner,
            if matches!(self.mode, ReplyMode::Small) {
                512
            } else {
                200_000
            },
            25_000,
            u64::MAX,
            "test",
        ))
    }
    async fn report(&self, report: ReportRequest) {
        self.reports.lock().unwrap().push(report);
    }
}

#[tokio::test]
async fn review_1201_d2_scoring_only_lab_does_not_lookup_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| conn.execute_batch(
        "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at)
         VALUES (1,'project','project','swe:constraints','CONSTRAINTS','Project-local scoring.','a',1,1,1,1);
         INSERT INTO memory_classification_items(project_path,memory_id,saved_revision,source_session_id,tool_call_part_id,save_ordinal,excerpt)
         VALUES ('project',1,1,'head','item',1,'Local evidence.');"
    )).unwrap();
    let runner = Runner::new(ReplyMode::ScoringOnly);
    let mut input = input();
    input.authority = Some(turn_two::workspace_tests::authority(Some(
        "workspace-scoring-only-lab",
    )));
    let outcome = run_case(
        &runner,
        &db.path,
        dir.path(),
        "fixture/model",
        &case(),
        input,
    )
    .await
    .unwrap();
    assert_eq!(outcome["outcome"], "complete", "{outcome}");
    assert_eq!(
        runner.sends.lock().unwrap().len(),
        2,
        "scoring-only turn still runs"
    );
    assert_eq!(
        *runner.workspace_reads.lock().unwrap(),
        0,
        "scoring-only turn must not ask about a workspace"
    );
}

#[tokio::test]
async fn review_1201_d2_lab_lookup_does_not_consume_the_live_workspace_warning() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let runner = Runner::new(ReplyMode::Valid);
    let authority = turn_two::workspace_tests::authority(Some("workspace-lab-warning-then-live"));
    let mut input = input();
    input.authority = Some(authority.clone());
    let (outcome, _) = crate::test_log::logged_async(run_case(
        &runner,
        &db.path,
        dir.path(),
        "fixture/model",
        &case(),
        input,
    ))
    .await;
    assert_eq!(outcome.unwrap()["outcome"], "complete");
    assert_eq!(
        *runner.workspace_reads.lock().unwrap(),
        1,
        "the lab had facts to compare"
    );
    let live_job = turn_two::workspace_tests::job(Some(authority));
    let (_, logs) =
        crate::test_log::logged_async(turn_two::workspace_rule(&runner, &live_job)).await;
    assert!(
        logs.contains("Entorhinal did not say which projects the workspace holds"),
        "first live lookup must log: {logs}"
    );
}

fn case() -> Case {
    Case {
        session: "head".into(),
        harness: "pi".into(),
        from: 1,
        until: 5,
    }
}

#[test]
fn review_1201_read_only_lab_connection_uses_the_context_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let conn = lab_store::open(&db.path).unwrap();
    let timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        timeout,
        crate::context_db::CONTEXT_BUSY_TIMEOUT.as_millis() as i64
    );
}

#[test]
fn review_1201_detached_snapshot_connection_uses_the_context_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (snapshot, _) =
        lab_store::snapshot(&db.path, "project", None, lab_store::SNAPSHOT_MAX).unwrap();
    snapshot.with_connection(|conn| {
        let timeout: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            timeout,
            crate::context_db::CONTEXT_BUSY_TIMEOUT.as_millis() as i64
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM pragma_database_list WHERE name='source'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    });
}

fn input() -> SessionInput {
    let mut request = super::super::account_wait_send_tests::job();
    request.project = Some("project".into());
    request.memory_enabled = true;
    SessionInput {
        request,
        authority: None,
        embedding: None,
    }
}

fn artifact_value(dir: &Path, file: &str) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join(file)).unwrap()).unwrap()
}

#[tokio::test]
async fn lab_reads_recoverable_reply_framing_in_both_turns() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    for (index, shape) in ReplyShape::ALL.into_iter().enumerate() {
        let mut runner = Runner::new(ReplyMode::Valid);
        runner.shape = Some(shape);
        let out = dir.path().join(format!("case-{index}"));
        make_dir(&out).unwrap();
        let status = run_case(&runner, &db.path, &out, "fixture/model", &case(), input())
            .await
            .unwrap();
        assert_eq!(
            artifact_value(&out, "turn-one.status.json")["candidates"],
            1,
            "{shape:?}"
        );
        assert_eq!(status["decisionsApplied"], 0, "{shape:?}: {status}");
        assert_eq!(runner.sends.lock().unwrap().len(), 2, "{shape:?}");
    }
}

fn digest(path: &Path) -> Vec<[u8; 32]> {
    use sha2::{Digest, Sha256};
    [
        path.to_path_buf(),
        PathBuf::from(format!("{}-wal", path.display())),
    ]
    .iter()
    .map(|path| Sha256::digest(std::fs::read(path).unwrap_or_default()).into())
    .collect()
}

#[tokio::test]
async fn pinned_lab_records_both_turns_without_changing_either_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let sessions = dir.path().join("sessions.db");
    let _store = crate::store::Store::open(&sessions).unwrap();
    for (index, (mode, outcome, reason)) in [
        (ReplyMode::Valid, "complete", ""),
        (ReplyMode::Invalid, "invalid", "invalid turn-one reply"),
        (ReplyMode::Limit, "invalid", "output limit"),
        (ReplyMode::Failed, "failed", "fixture failed send"),
        (ReplyMode::Account, "stopped", "account_limit_exhausted"),
        (ReplyMode::Small, "does_not_fit", "does not fit this model"),
    ]
    .into_iter()
    .enumerate()
    {
        let runner = Runner::new(mode);
        let out = dir.path().join(format!("case-{index}"));
        make_dir(&out).unwrap();
        let before = (digest(&db.path), digest(&sessions));
        let status = run_case(&runner, &db.path, &out, "fixture/model", &case(), input())
            .await
            .unwrap();
        assert_eq!(status["outcome"], outcome, "{status}");
        assert!(
            reason.is_empty() || status["reason"].as_str().unwrap().contains(reason),
            "{status}"
        );
        assert_eq!((digest(&db.path), digest(&sessions)), before);
        let selects = runner.selects.lock().unwrap();
        assert_eq!(selects.len(), 1);
        assert_eq!(selects[0].pin.as_deref(), Some("fixture/model"));
        assert!(selects[0].exclude.is_none());
        let sends = runner.sends.lock().unwrap();
        assert_eq!(
            sends.len(),
            if matches!(mode, ReplyMode::Valid) {
                2
            } else if matches!(mode, ReplyMode::Small) {
                0
            } else {
                1
            }
        );
        assert_eq!(runner.reports.lock().unwrap().len(), 1);
        if let Some((child, first)) = sends.first() {
            assert_eq!(child.harness, BENCH);
            assert_eq!(first.session_class.as_deref(), Some("bench"));
            assert_eq!(first.runner_params["tools"], json!([]));
            assert_eq!(first.runner_params["context_management"], "none");
            assert_eq!(artifact_value(&out, "turn-one.request.json"), json!(first));
            assert!(out.join("turn-one.reply.json").exists());
            for (to, request) in sends.iter() {
                assert_eq!(to, child);
                assert_eq!(request.route_decision_id.as_deref(), Some("decision"));
                assert_eq!(
                    request.runner_params["model"],
                    json!({"provider":"fixture","model":"model"})
                );
                assert_eq!(
                    request.runner_params["generation"],
                    json!({"temperature":0.1,"max_output_tokens":25_000})
                );
            }
        }
        assert!(out.join("turn-one.status.json").exists());
        if matches!(mode, ReplyMode::Valid) {
            let first = artifact_value(&out, "turn-one.status.json");
            assert_eq!(first["anchored"], 1);
            assert_eq!(first["candidates"], 1);
            assert_eq!(
                artifact_value(&out, "turn-two.request.json"),
                json!(sends[1].1)
            );
            assert!(out.join("turn-two.reply.json").exists());
            assert_eq!(
                artifact_value(&out, "turn-two.status.json")["decisionsApplied"],
                0
            );
        }
    }
}

#[tokio::test]
async fn pinned_lab_uses_the_same_turn_one_prompt_as_a_live_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let lab = Runner::new(ReplyMode::Valid);
    let input = input();
    run_case(
        &lab,
        &db.path,
        dir.path(),
        "fixture/model",
        &case(),
        SessionInput {
            request: input.request.clone(),
            authority: None,
            embedding: None,
        },
    )
    .await
    .unwrap();
    let live = Runner::new(ReplyMode::Valid);
    let result = super::super::run(&live, Some(&db), &input.request)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.validated.compartments.len(), 1);
    let live = live.sends.lock().unwrap();
    let lab = lab.sends.lock().unwrap();
    assert_eq!(lab[0].1.prompt, live[0].1.prompt);
    let mut params = lab[0].1.runner_params.clone();
    assert_eq!(params.remove("context_management"), Some(json!("none")));
    assert_eq!(params, live[0].1.runner_params);
    assert_eq!(live[0].1.session_class.as_deref(), Some("summary"));
    db.with_connection(|conn| {
        assert_eq!(conn.query_row("SELECT count(*) FROM memory_stage_attempts WHERE stage='turn_one' AND state='dispatched'", [], |row| row.get::<_, i64>(0)).unwrap(),1);
        assert_eq!(conn.query_row("SELECT count(*) FROM memory_publications", [], |row| row.get::<_, i64>(0)).unwrap(),1);
    });
}

#[tokio::test]
async fn an_unheld_session_is_reported_without_selecting_a_route() {
    let dir = tempfile::tempdir().unwrap();
    let client = Runner::new(ReplyMode::Valid);
    let module = crate::module::Module::new(
        Runner::new(ReplyMode::Valid),
        crate::pass::Settings::default(),
        None,
        None,
    );
    let spec = Spec {
        route: "fixture/model".into(),
        out_dir: dir.path().to_path_buf(),
        cases: Some(vec![case()]),
        max_cases: 1,
        per_session: 1,
    };
    let result = execute_cases(&client, &dir.path().join("absent.db"), &spec, |case| {
        let module = &module;
        async move { module.summary_lab_session(&case).await }
    })
    .await
    .unwrap();
    assert_eq!(result["cases"][0]["status"]["outcome"], "skipped");
    assert!(result["cases"][0]["status"]["reason"]
        .as_str()
        .unwrap()
        .contains("does not hold"));
    assert!(client.selects.lock().unwrap().is_empty());
}

#[tokio::test]
async fn account_limit_stops_before_reading_any_later_case() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let client = Runner::new(ReplyMode::Account);
    let spec = Spec {
        route: "fixture/model".into(),
        out_dir: dir.path().to_path_buf(),
        cases: Some(vec![case(), case()]),
        max_cases: 2,
        per_session: 1,
    };
    let mut opened = 0;
    let result = execute_cases(&client, &db.path, &spec, |_| {
        opened += 1;
        std::future::ready(Ok(input()))
    })
    .await
    .unwrap();
    assert_eq!(opened, 1);
    assert_eq!(result["outcome"], "stopped");
    assert_eq!(result["cases"][0]["status"]["outcome"], "stopped");
    assert_eq!(result["cases"][1]["status"]["outcome"], "skipped");
    assert!(!dir.path().join("bench-01").exists());
}

#[test]
fn bounded_snapshot_copies_5000_vectors_but_not_other_projects() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch("WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<5001)
            INSERT INTO memories (id, category, origin_category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at,level,owner_id)
            SELECT i, 'swe:project-rules', 'PROJECT_RULES', printf('Parser check %d',i), printf('hash%d',i),1,1,1,1,'project',
                   CASE WHEN i<=5000 THEN 'project' ELSE 'other' END FROM seq;
            INSERT INTO memory_embeddings SELECT id, zeroblob(4096), 'fixture' FROM memories;").unwrap();
    });
    let began = std::time::Instant::now();
    let (copy, bytes) =
        lab_store::snapshot(&db.path, "project", None, lab_store::SNAPSHOT_MAX).unwrap();
    println!(
        "5,000 vectors: {bytes} SQLite bytes in {:?}",
        began.elapsed()
    );
    copy.with_connection(|conn| {
        for table in ["memories", "memory_embeddings"] {
            assert_eq!(
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                5000
            );
        }
    });
    let Err(error) = lab_store::snapshot(&db.path, "project", None, 4 << 20) else {
        panic!("the vectors exceed the 4 MiB test bound")
    };
    assert!(error.contains("4194304"), "{error}");
}

#[test]
fn newest_completed_runs_are_limited_per_session_and_globally() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        for (index, (session, status)) in [("a","success"),("b","success"),("c","success"),("a","success"),("a","success"),("b","failed")].into_iter().enumerate() {
            conn.execute("INSERT INTO subagent_invocations(session_id,harness,subagent,task,provider_id,model_id,started_at,status) VALUES (?1,'pi','historian','turn_one','fixture','model',0,'completed')", [session]).unwrap();
            conn.execute("INSERT INTO historian_runs(session_id,harness,subagent_invocation_id,run_kind,status,chunk_start_ordinal,chunk_end_ordinal,created_at)
                VALUES (?1,'pi',?2,'incremental',?3,?4,?4+2,?4)",rusqlite::params![session,conn.last_insert_rowid(),status,index as i64]).unwrap();
        }
        let cases = lab_store::cases(conn, 3, 1).unwrap();
        assert_eq!(cases.iter().map(|case|(case.session.as_str(),case.from,case.until)).collect::<Vec<_>>(),[("a",4,7),("c",2,5),("b",1,4)]);
        assert_eq!(lab_store::cases(conn,2,2).unwrap().iter().map(|case|case.from).collect::<Vec<_>>(),[4,3]);
    });
}
