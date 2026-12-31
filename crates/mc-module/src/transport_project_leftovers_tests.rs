use super::*;
use crate::app_read::project_removal::leftovers;
use crate::user_commands::delete_approval::{Check, FakeCheck};
use subc_client_rs::OperatorConfirmError;

#[path = "transport_projects_list_tests.rs"]
mod projects_list_tests;

const COMMAND: &str = "project_leftovers_delete";
const RESOLVE: &str = "resolve_project_id";
const REQUEST: &str = "leftovers-test";
const CHANNEL: u16 = 73;
const SAMPLE_DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Leftovers {
    fixture: Fixture,
    handler: Handler,
    entorhinal: Arc<codemode_tests::TestEntorhinal>,
}

impl Leftovers {
    async fn new() -> Self {
        Self::open(removal_fixture()).await
    }

    async fn open(fixture: Fixture) -> Self {
        let entorhinal = Arc::new(codemode_tests::TestEntorhinal::default());
        answer_project(&entorhinal, PROJECT, false);
        let mut client = SubcRunnerClient::new(
            fixture.dir.path().join("unused-leftovers-socket"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        );
        client.test_entorhinal = Some(entorhinal.clone());
        let mut handler = Handler::new(Module::new(
            client,
            crate::pass::Settings::default(),
            Some(ContextDb::open(&fixture.dir.path().join("context.db")).unwrap()),
            Some(Store::open(&fixture.dir.path().join("sessions.db")).unwrap()),
        ));
        handler.removal_inputs = Some(RemovalTestInputs {
            computer: COMPUTER.into(),
            now: AtomicI64::new(crate::memory_writes::now_ms()),
            receipts: Mutex::default(),
        });
        let mut route = bind(
            management(),
            Principal::Reserved {
                module_id: "occipital".into(),
            },
            DESKTOP,
        );
        route.handle = RouteHandle::detached(CHANNEL, 1);
        let _ = handler.on_bind(&route).await;
        assert!(handler.command_bound.lock().unwrap().contains_key(&CHANNEL));
        Self {
            fixture,
            handler,
            entorhinal,
        }
    }

    async fn restart(self) -> Self {
        let Self {
            fixture, handler, ..
        } = self;
        let exit = handler.module.observe_app_reader_exit();
        drop(handler);
        exit.recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
        Self::open(fixture).await
    }

    fn db(&self) -> &ContextDb {
        self.handler.module.store_db().unwrap()
    }

    async fn review(&self, groups: &str) -> Value {
        let caller = desktop(&self.handler).await;
        let reviewed = review_reply(&self.handler, &caller, PROJECT).await;
        let digest = reviewed["result"]["review_digest"].as_str().unwrap();
        params(PROJECT, digest, groups)
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        check: &FakeCheck,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        let body = serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
        self.handler
            .command_with_check(CHANNEL, &body, Check::Fake(check))
            .await
            .unwrap()
    }

    async fn preview(&self, params: Value) -> Value {
        self.call("commands.preview", params, &no_question)
            .await
            .unwrap()
    }

    async fn run(&self, params: Value, check: &FakeCheck) -> Value {
        self.call("commands.run", params, check).await.unwrap()
    }

    async fn status(&self, request_id: &str) -> Value {
        let caller = desktop(&self.handler).await;
        status_reply(&self.handler, &caller, request_id).await["result"].clone()
    }

    fn state(&self) -> [i64; 4] {
        self.fixture.context().query_row(
            "SELECT (SELECT count(*) FROM memories), (SELECT count(*) FROM notes),
                    (SELECT count(*) FROM primers), (SELECT count(*) FROM context_store_meta WHERE key LIKE 'ck_mc_project_leftovers:%')",
            [], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]),
        ).unwrap()
    }

    fn sql(&self, sql: &str) {
        self.fixture.context().execute_batch(sql).unwrap();
    }
}

fn answer_project(ento: &codemode_tests::TestEntorhinal, id: &str, exists: bool) {
    ento.answer(
        RESOLVE,
        json!({"result": {
            "projectId": id, "via": if exists { "current" } else { "gone" }, "gone": !exists,
            "generation": 4, "incarnation": "0123456789abcdef",
        }}),
    );
}

fn answer_unmanaged(ento: &codemode_tests::TestEntorhinal, project: &str) {
    // Without the opt-in, the registry hides the personal project.
    answer_project(ento, project, false);
    ento.answer_for(
        RESOLVE,
        json!({"projectId": project, "include_unmanaged": true}),
        json!({"result": {
            "projectId": project, "via": "unmanaged", "gone": false, "unmanaged": true,
        }}),
    );
}

fn params(project: &str, digest: &str, groups: &str) -> Value {
    json!({"id": COMMAND, "subject": {"kind": "project", "project_id": project},
        "args": {"groups": groups, "review_digest": digest},
        "caller": {"app": "desktop", "admission": "operator_app"}})
}

fn run_params(mut params: Value, preview: &Value, request_id: &str) -> Value {
    params["preview_version"] = preview["version"].clone();
    params["request_id"] = json!(request_id);
    params
}

fn yes(_: String, _: &'static str) -> crate::user_commands::delete_approval::FakeReply {
    Box::pin(async { Ok(()) })
}

fn no_question(_: String, _: &'static str) -> crate::user_commands::delete_approval::FakeReply {
    panic!("a refusal or repeat must not ask for approval")
}

#[tokio::test]
async fn project_leftovers_checks_the_resolution_form_and_id() {
    let f = Leftovers::new().await;
    let client = f.handler.module.runner_client();
    for (name, via, gone, returned_id, expected) in [
        ("current project", "current", false, PROJECT, Some(true)),
        ("renamed project", "alias", false, "pj-new-name", Some(true)),
        ("confirmed absent", "gone", true, PROJECT, Some(false)),
        ("unknown form", "unknown", true, PROJECT, None),
        ("contradictory form", "current", true, PROJECT, None),
        (
            "absent different project",
            "gone",
            true,
            "pj-other-id",
            None,
        ),
    ] {
        f.entorhinal.answer(
            RESOLVE,
            json!({"result": {
                "projectId": returned_id, "via": via, "gone": gone,
                "generation": 4, "incarnation": "0123456789abcdef",
            }}),
        );
        assert_eq!(
            leftovers::project_exists(client, PROJECT).await,
            expected,
            "{name}"
        );
    }
    assert_eq!(f.entorhinal.calls(RESOLVE).len(), 6);
    assert!(f
        .entorhinal
        .calls(RESOLVE)
        .iter()
        .all(|call| call["params"] == json!({"projectId": PROJECT, "include_unmanaged": true})));
}

#[tokio::test]
async fn project_leftovers_decodes_the_five_project_resolutions() {
    let f = Leftovers::new().await;
    macro_rules! recorded {
        ($kind:literal) => {
            include_str!(concat!(
                "../testdata/ento-unmanaged-projects-v1/resolve-project-id-",
                $kind,
                ".json"
            ))
        };
    }
    let client = f.handler.module.runner_client();
    for (recording, expected) in [
        (recorded!("current"), Some(true)),
        (recorded!("alias"), Some(true)),
        (recorded!("unmanaged"), Some(true)),
        (recorded!("removed"), Some(false)),
        (recorded!("unknown"), None),
    ] {
        let [row]: [Value; 1] = serde_json::from_str(recording).unwrap();
        f.entorhinal.answer(RESOLVE, row["reply"].clone());
        let project = row["params"]["projectId"].as_str().unwrap();
        assert_eq!(leftovers::project_exists(client, project).await, expected);
        assert_eq!(
            *f.entorhinal.calls(RESOLVE).last().unwrap(),
            json!({"method": row["method"], "params": row["params"]})
        );
    }
    let wrong = json!({"result": {"projectId": "pj-other", "via": "unmanaged", "gone": false, "unmanaged": true}});
    f.entorhinal.answer(RESOLVE, wrong);
    assert_eq!(leftovers::project_exists(client, PROJECT).await, None);
    // Two statements that contradict each other never permit a deletion.
    let both =
        json!({"result": {"projectId": PROJECT, "via": "gone", "gone": true, "unmanaged": true}});
    f.entorhinal.answer(RESOLVE, both);
    assert_eq!(leftovers::project_exists(client, PROJECT).await, None);
}

#[tokio::test(start_paused = true)]
async fn project_leftovers_rejects_timeout_and_refusal_but_accepts_a_legacy_reply() {
    let f = Leftovers::new().await;
    let params = f.review("notes").await;
    let before = f.state();
    let preview = f.preview(params.clone()).await;
    f.entorhinal.pending(RESOLVE);
    let start = tokio::time::Instant::now();
    assert_eq!(f.preview(params.clone()).await["reason"], "unavailable");
    assert_eq!(start.elapsed(), std::time::Duration::from_secs(5));
    assert_eq!(
        f.run(
            run_params(params.clone(), &preview, "no-resolution"),
            &no_question
        )
        .await["outcome"],
        "unavailable"
    );
    assert_eq!(f.state(), before);

    let calls = f.entorhinal.calls(RESOLVE).len();
    f.entorhinal.refuse_as(RESOLVE, "invalid_params");
    assert_eq!(f.preview(params.clone()).await["reason"], "unavailable");
    assert_eq!(f.entorhinal.calls(RESOLVE).len(), calls + 1);
    assert_eq!(f.state(), before);

    answer_project(&f.entorhinal, PROJECT, false);
    assert_eq!(
        f.run(run_params(params, &preview, "legacy-resolution"), &yes)
            .await["outcome"],
        "applied"
    );
    assert!(f.state()[1] < before[1]);
}

#[tokio::test]
async fn deletes_only_chats_that_still_belong_to_the_removed_project() {
    delete_only_the_chat_without_an_ownership_dispute(None).await;
}

#[tokio::test]
async fn leftovers_keeps_a_chat_whose_saved_states_name_two_projects() {
    // The removed project sorts first. Picking the first saved state would
    // put the disputed chat in that project's deletion preview.
    let other = format!("{PROJECT}-other");
    delete_only_the_chat_without_an_ownership_dispute(Some(&other)).await;
}

async fn delete_only_the_chat_without_an_ownership_dispute(other_project: Option<&str>) {
    let f = Leftovers::new().await;
    let store = Store::open(&f.fixture.dir.path().join("sessions.db")).unwrap();
    for (chat, runner, project) in [
        ("reopened", "thalamus-harness", None),
        ("stayed", "thalamus-harness", Some(PROJECT)),
        ("disputed", "thalamus-harness", Some(PROJECT)),
        ("disputed", "other-runner", other_project),
    ] {
        store
            .save(
                &SessionRef::new(runner, "opencode2", chat),
                &crate::store::Durable {
                    preset: Some("head".into()),
                    setup_scope: Some(crate::store::SetupScope {
                        workdir: Some("/work".into()),
                        project: project.map(|id| crate::route::Project {
                            id: id.into(),
                            root: "/work".into(),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    drop(store);
    let context = f.fixture.context();
    // Limit this review to the three chats with known outcomes.
    context
        .execute(
            "DELETE FROM session_projects WHERE project_path = ?1",
            [PROJECT],
        )
        .unwrap();
    for chat in ["reopened", "stayed", "disputed"] {
        context
            .execute(
                "INSERT INTO session_projects(session_id,harness,project_path,updated_at)
             VALUES (?1,'opencode2',?2,1)",
                rusqlite::params![chat, PROJECT],
            )
            .unwrap();
        context.execute(
            "INSERT INTO notes(type,status,content,harness,session_id,project_path,created_at,updated_at)
             VALUES ('session','active','My handover note','opencode2',?1,?2,1,1)",
            rusqlite::params![chat, PROJECT],
        ).unwrap();
    }

    let params = f.review("chats").await;
    let preview = f.preview(params.clone()).await;
    assert_eq!(preview["available"], true, "{preview}");
    let chats = preview["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fact| fact["label"] == "Chat summaries and search entries: chats")
        .expect("the preview counts the chats");
    let preview_count = chats["value"].as_f64();
    let result = f
        .run(run_params(params, &preview, "projectless-chat"), &yes)
        .await;
    assert_eq!(result["outcome"], "applied", "{result}");
    let kept: Vec<String> = context
        .prepare(
            "SELECT session_id FROM notes WHERE content='My handover note' ORDER BY session_id",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        (preview_count, kept),
        (
            Some(1.0),
            vec!["disputed".to_owned(), "reopened".to_owned()]
        )
    );
}

#[tokio::test]
async fn deletes_only_reviewed_groups_and_keeps_revised_memory() {
    let f = Leftovers::new().await;
    let params = f.review("memories_local,notes").await;
    let preview = f.preview(params.clone()).await;
    assert_eq!(preview["available"], true);
    let context = f.fixture.context();
    let target: i64 = context
        .query_row(
            "SELECT MIN(id) FROM memories WHERE owner_id = ?1 AND global_id IS NULL",
            [PROJECT],
            |r| r.get(0),
        )
        .unwrap();
    let remaining_memories = || -> Vec<i64> {
        context
            .prepare("SELECT id FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let expected_memories: Vec<i64> = context.prepare("SELECT id FROM memories
        WHERE id = ?2 OR NOT (level = 'project' AND owner_id = ?1 AND global_id IS NULL) ORDER BY id")
        .unwrap().query_map(rusqlite::params![PROJECT, target], |row| row.get(0)).unwrap()
        .collect::<rusqlite::Result<_>>().unwrap();
    let observations = || {
        context.query_row("SELECT count(*) FROM memory_observations WHERE project_id = ?1 AND global_id IS NULL",
        [PROJECT], |row| row.get::<_, i64>(0)).unwrap()
    };
    let reviewed_observations = observations();
    context
        .execute(
            "UPDATE memories SET content = 'Changed after the review' WHERE id = ?1",
            [target],
        )
        .unwrap();
    context.execute("INSERT INTO notes(type,status,content,project_path,surface_condition,created_at,updated_at)
        VALUES ('smart','pending','Note added after review',?1,'later',1,1)", [PROJECT]).unwrap();
    let before = f.state();
    let run = run_params(params, &preview, REQUEST);
    let answer = f
        .run(run.clone(), &|summary, op| {
            assert_eq!(op, COMMAND);
            assert!(summary.contains("on this computer only"));
            assert!(summary.contains("notes") || summary.contains("1 note"));
            assert!(!summary.contains("Changed after the review"));
            Box::pin(async { Ok(()) })
        })
        .await;
    assert_eq!(answer["outcome"], "applied");
    let status = f.status(REQUEST).await;
    assert_eq!(status["receipt"], "none");
    assert_eq!(status["groups"].as_array().unwrap().len(), 2);
    assert_eq!(group(&status, "notes")["status"], "done");
    assert!(group(&status, "notes")["deleted"].as_u64().unwrap() > 0);
    assert_eq!(group(&status, "notes")["kept_changed"], 1);
    let remaining_notes: Vec<String> = context
        .prepare("SELECT content FROM notes WHERE project_path = ?1 AND type <> 'session'")
        .unwrap()
        .query_map([PROJECT], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(remaining_notes, ["Note added after review"]);
    let memory = group(&status, "memories_local");
    assert_eq!(memory["kept_changed"], 1);
    assert_eq!(remaining_memories(), expected_memories);
    assert_eq!(observations(), 0);
    assert_eq!(
        memory["deleted"],
        before[0] - expected_memories.len() as i64 + reviewed_observations
    );
    assert_eq!(f.state()[2], before[2], "stored answers were not chosen");
    assert_eq!(
        context
            .query_row(
                "SELECT content FROM memories WHERE id = ?1",
                [target],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "Changed after the review"
    );
    assert_eq!(f.run(run, &no_question).await, answer);
    assert_eq!(
        f.entorhinal.calls(RESOLVE)[0]["params"],
        json!({"projectId": PROJECT, "include_unmanaged": true})
    );
}

#[tokio::test]
async fn all_review_groups_fit_in_the_preview_with_both_scopes() {
    let f = Leftovers::new().await;
    f.handler.module.set_test_removal_sharing(State::On);
    let params = f.review(&leftovers::GROUPS.join(",")).await;
    let preview = f.preview(params).await;
    assert_eq!(preview["available"], true);
    let effect = preview["effect"].as_str().unwrap();
    assert!(effect.contains("here only") && effect.contains("all your computers"));
    let facts = preview["facts"].as_array().unwrap();
    assert!(facts
        .iter()
        .any(|fact| fact["label"] == "Shared stored answers"));
    assert!(facts.iter().any(|fact| fact["label"] == "Project notes"));
}

#[tokio::test(start_paused = true)]
async fn no_approval_survives_declined_expired_or_unavailable_confirmation() {
    let f = Leftovers::new().await;
    let params = f.review("notes").await;
    let preview = f.preview(params.clone()).await;
    assert_eq!(preview["available"], true);
    let before = f.state();
    let declined = f
        .run(run_params(params.clone(), &preview, "declined"), &|_, _| {
            Box::pin(async { Err(OperatorConfirmError::Declined) })
        })
        .await;
    assert_eq!(declined["outcome"], "approval_declined");
    let expired = f
        .run(run_params(params.clone(), &preview, "expired"), &|_, _| {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_secs(291)).await;
                Ok(())
            })
        })
        .await;
    assert_eq!(expired["outcome"], "approval_expired");
    let unavailable = f
        .run(run_params(params, &preview, "unavailable"), &|_, _| {
            Box::pin(async { Err(OperatorConfirmError::PresenceUnavailable) })
        })
        .await;
    assert_eq!(unavailable["outcome"], "approval_unavailable");
    assert_eq!(f.state(), before);
}

#[tokio::test]
async fn registry_checks_are_required_at_preview_and_after_the_yes() {
    let f = Leftovers::new().await;
    let params = f.review("notes").await;
    let before = f.state();
    answer_project(&f.entorhinal, PROJECT, true);
    assert_eq!(f.preview(params.clone()).await["reason"], "project_exists");
    f.entorhinal.refuse(RESOLVE);
    assert_eq!(f.preview(params.clone()).await["reason"], "unavailable");
    for (id, reason) in [
        ("comes-back", "project_exists"),
        ("silent", "unavailable"),
        ("unmanaged", "project_exists"),
    ] {
        answer_project(&f.entorhinal, PROJECT, false);
        let preview = f.preview(params.clone()).await;
        assert_eq!(preview["available"], true);
        let run = run_params(params.clone(), &preview, id);
        let entorhinal = f.entorhinal.clone();
        let answer = f
            .run(run, &move |_, _| {
                match id {
                    "comes-back" => answer_project(&entorhinal, PROJECT, true),
                    "unmanaged" => answer_unmanaged(&entorhinal, PROJECT),
                    _ => entorhinal.no_answer(RESOLVE),
                }
                Box::pin(async { Ok(()) })
            })
            .await;
        assert_eq!(answer["outcome"], reason);
        assert_eq!(f.state(), before);
        assert_eq!(f.status(id).await["groups"], json!([]));
    }
}

#[tokio::test]
async fn refuses_expired_foreign_and_mismatched_reviews_or_groups() {
    let f = Leftovers::new().await;
    f.handler.module.set_test_removal_sharing(State::Disabled);
    let reviewed = f.review("notes").await;
    let preview = f.preview(reviewed.clone()).await;
    let digest = reviewed["args"]["review_digest"].as_str().unwrap();
    let before = f.state();
    let context = f.fixture.context();
    context
        .execute(
            "UPDATE project_removal_reviews SET computer = 'another' WHERE review_digest = ?1",
            [digest],
        )
        .unwrap();
    assert_eq!(
        f.preview(reviewed.clone()).await["reason"],
        "review_expired"
    );
    context
        .execute(
            "UPDATE project_removal_reviews SET computer = ?1 WHERE review_digest = ?2",
            [COMPUTER, digest],
        )
        .unwrap();
    answer_project(&f.entorhinal, "pj-other-request", false);
    assert_eq!(
        f.preview(params("pj-other-request", digest, "notes")).await["reason"],
        "review_expired"
    );
    answer_project(&f.entorhinal, PROJECT, false);
    assert_eq!(
        f.preview(params(PROJECT, &"0".repeat(64), "notes")).await["reason"],
        "review_expired"
    );
    assert_eq!(
        f.preview(params(PROJECT, digest, "notes,answers_shared"))
            .await["reason"],
        "review_mismatch"
    );
    for groups in ["notes,bogus", "notes,notes"] {
        let actual = f
            .call(
                "commands.run",
                run_params(params(PROJECT, digest, groups), &preview, "invalid"),
                &no_question,
            )
            .await;
        assert!(actual.is_err(), "accepted {groups}");
    }
    context
        .execute(
            "UPDATE project_removal_reviews SET expires_at_ms = 0 WHERE review_digest = ?1",
            [digest],
        )
        .unwrap();
    assert_eq!(
        f.run(run_params(reviewed, &preview, REQUEST), &no_question)
            .await["outcome"],
        "review_expired"
    );
    assert_eq!(f.state(), before);
}

#[tokio::test]
async fn resumes_durable_approval_and_rechecks_after_restart() {
    use crate::user_commands::owner::DeleteCrash;
    use futures_util::FutureExt;
    use std::panic::AssertUnwindSafe;
    for (comes_back, unmanaged) in [(false, false), (true, false), (true, true)] {
        let f = Leftovers::new().await;
        let params = f.review("notes").await;
        let preview = f.preview(params.clone()).await;
        let request = run_params(params, &preview, REQUEST);
        let before = f.state();
        f.handler
            .module
            .stop_delete_at(DeleteCrash::LeftoversApproved);
        assert!(AssertUnwindSafe(f.run(request.clone(), &yes))
            .catch_unwind()
            .await
            .is_err());
        assert!(leftovers::load(f.db(), COMPUTER, REQUEST)
            .unwrap()
            .is_some());
        assert_eq!(
            f.state()[1],
            before[1],
            "nothing deleted before the restart"
        );
        let f = f.restart().await;
        f.entorhinal.no_answer(RESOLVE);
        f.handler.module.test_removal_round(COMPUTER, vec![]).await;
        assert_eq!(
            group(&f.status(REQUEST).await, "notes")["status"],
            "pending"
        );
        assert_eq!(f.state()[1], before[1]);
        if unmanaged {
            answer_unmanaged(&f.entorhinal, PROJECT);
        } else {
            answer_project(&f.entorhinal, PROJECT, comes_back);
        }
        f.handler.module.test_removal_round(COMPUTER, vec![]).await;
        let status = f.status(REQUEST).await;
        let expected = if comes_back { "project_exists" } else { "done" };
        assert_eq!(group(&status, "notes")["status"], expected);
        if comes_back {
            assert_eq!(f.state()[1], before[1]);
        } else {
            assert!(f.state()[1] < before[1]);
        }
        let answer = f.run(request.clone(), &no_question).await;
        assert_eq!(
            answer["outcome"],
            if comes_back {
                "project_exists"
            } else {
                "applied"
            }
        );
        let state = f.state();
        assert_eq!(f.run(request, &no_question).await, answer);
        assert_eq!(f.state(), state);
    }
}

const BLOCK_NOTES: &str = "CREATE TRIGGER leftovers_test_hold BEFORE DELETE ON notes
    BEGIN SELECT RAISE(ABORT, 'notes temporarily unavailable'); END;";

#[tokio::test]
async fn project_leftovers_conflicts_neither_replay_nor_delete() {
    let f = Leftovers::new().await;
    let original = f.review("notes").await;
    let mut other_groups = original.clone();
    other_groups["args"]["groups"] = json!("answers_local");
    let other_review = f.review("notes").await;
    assert_ne!(
        other_review["args"]["review_digest"],
        original["args"]["review_digest"]
    );
    let mut runs = Vec::new();
    for params in [original, other_groups, other_review] {
        let preview = f.preview(params.clone()).await;
        assert_eq!(preview["available"], true);
        runs.push(run_params(params, &preview, REQUEST));
    }
    f.sql(BLOCK_NOTES);
    let started = f.run(runs[0].clone(), &yes).await;
    assert_eq!(started["outcome"], "started");
    f.sql("DROP TRIGGER leftovers_test_hold");

    for expected in ["pending", "done"] {
        let status = f.status(REQUEST).await;
        assert_eq!(group(&status, "notes")["status"], expected);
        let before = f.state();
        for conflict in &runs[1..] {
            assert_eq!(
                f.run(conflict.clone(), &no_question).await,
                json!({"outcome":"request_conflict"})
            );
            assert_eq!(f.state(), before);
            assert_eq!(f.status(REQUEST).await, status);
        }
        assert_eq!(f.run(runs[0].clone(), &no_question).await, started);
        if expected == "pending" {
            f.handler.module.test_removal_round(COMPUTER, vec![]).await;
            assert!(f.state()[1] < before[1]);
        }
    }
}

#[tokio::test]
async fn project_leftovers_approval_is_only_loaded_or_resumed_on_its_computer() {
    const OTHER: &str = "fedcba9876543210fedcba9876543210";
    let mut f = Leftovers::new().await;
    f.handler.removal_inputs.as_mut().unwrap().computer = OTHER.into();
    let params = f.review("notes").await;
    let preview = f.preview(params.clone()).await;
    f.sql(BLOCK_NOTES);
    let answer = f.run(run_params(params, &preview, REQUEST), &yes).await;
    assert_eq!(answer["outcome"], "started");

    let loaded = leftovers::load(f.db(), OTHER, REQUEST).unwrap().unwrap();
    assert_eq!(loaded.computer(), OTHER);
    assert!(loaded.state() == leftovers::State::Running);
    assert!(
        leftovers::load(f.db(), COMPUTER, REQUEST)
            .unwrap()
            .is_none(),
        "a foreign approval cannot answer here"
    );

    let jobs = leftovers::unfinished(f.db(), OTHER).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].request_id(), REQUEST);
    assert!(
        leftovers::unfinished(f.db(), COMPUTER).unwrap().is_empty(),
        "a foreign approval cannot resume here"
    );
}

#[tokio::test]
async fn leftovers_delete_queues_its_projects_side_chat_for_one_selected_group() {
    use crate::attribution::{Attribution, Purpose};
    use cortexkit_role_compaction::read::SessionRef;
    let f = Leftovers::new().await;
    for (project, name) in [
        (PROJECT, "mc-dream:own:0.0"),
        ("another-project", "mc-dream:other:0.0"),
    ] {
        let purpose = Purpose::dream("task", Some(project));
        let child = SessionRef::new("runner", "harness", name);
        assert!(Attribution {
            db: f.db(),
            purpose: &purpose,
            deletion_fence: None
        }
        .record(&child));
    }
    let params = f.review("notes").await;
    let preview = f.preview(params.clone()).await;
    let answer = f.run(run_params(params, &preview, REQUEST), &yes).await;
    assert_eq!(answer["outcome"], "applied", "{answer}");
    let names: Vec<_> = f
        .db()
        .with_connection(|conn| mc_db::side_chats::due(conn, crate::memory_writes::now_ms(), 10))
        .unwrap()
        .into_iter()
        .map(|release| release.chat.session)
        .collect();
    assert_eq!(names, ["mc-dream:own:0.0"]);
}

#[tokio::test]
async fn project_leftovers_reports_only_groups_with_changed_rows_kept() {
    for changed in [None, Some("notes"), Some("answers_local")] {
        let f = Leftovers::new().await;
        let params = f.review("notes,answers_local").await;
        let preview = f.preview(params.clone()).await;
        let expected = match changed {
            Some("notes") => {
                f.fixture
                    .context()
                    .execute(
                        "UPDATE notes SET content = 'Changed note' WHERE id = (
                     SELECT MIN(id) FROM notes WHERE project_path = ?1 AND type <> 'session')",
                        [PROJECT],
                    )
                    .unwrap();
                vec![
                    json!({"label":"Project notes kept because they changed","unit":"count","value":1.0}),
                ]
            }
            Some("answers_local") => {
                f.fixture
                    .context()
                    .execute(
                        "UPDATE primers SET answer = 'Changed answer' WHERE project_path = ?1",
                        [PROJECT],
                    )
                    .unwrap();
                vec![
                    json!({"label":"Local stored answers kept because they changed","unit":"count","value":1.0}),
                ]
            }
            _ => Vec::new(),
        };
        let answer = f.run(run_params(params, &preview, REQUEST), &yes).await;
        assert_eq!(answer["outcome"], "applied");
        let kept: Vec<_> = answer["facts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|fact| {
                fact["label"]
                    .as_str()
                    .unwrap()
                    .contains("kept because they changed")
            })
            .cloned()
            .collect();
        assert_eq!(kept, expected, "changed group: {changed:?}");
    }
}

#[tokio::test]
async fn started_answer_replays_even_after_a_receipt_round_finishes_the_work() {
    let f = Leftovers::new().await;
    let params = f.review("notes,answers_local").await;
    let preview = f.preview(params.clone()).await;
    let id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let request = run_params(params, &preview, id);
    f.sql(BLOCK_NOTES);
    let answer = f.run(request.clone(), &yes).await;
    assert_eq!(answer["outcome"], "started");
    assert_eq!(f.state()[2], 0);
    assert_eq!(group(&f.status(id).await, "notes")["status"], "pending");
    f.sql("DROP TRIGGER leftovers_test_hold");
    let f = f.restart().await;
    // Even a receipt with the same external ID cannot see the owner's work.
    let receipt = crate::app_read::project_removal::receipt::Receipt {
        removal_id: id.into(),
        project_id: PROJECT.into(),
        removed_at_ms: NOW,
        owners: vec![crate::app_read::project_removal::receipt::Owner {
            computer: COMPUTER.into(),
            module: crate::MODULE_ID.into(),
            scope: Scope::ThisComputer,
            review_digest: "0".repeat(64),
            selected: vec!["notes".into()],
            shared_with: None,
        }],
    };
    f.handler
        .module
        .test_removal_round(COMPUTER, vec![receipt.clone()])
        .await;
    let progress = f.status(id).await;
    assert_eq!(group(&progress, "notes")["status"], "done");
    assert_eq!(group(&progress, "answers_local")["deleted"], 1);
    f.handler
        .module
        .test_removal_round(COMPUTER, vec![receipt])
        .await;
    assert_eq!(f.status(id).await, progress);
    assert_eq!(f.run(request, &no_question).await, answer);
}

#[tokio::test]
async fn stops_unfinished_groups_if_a_partly_deleted_project_returns() {
    let f = Leftovers::new().await;
    let params = f.review("notes,answers_local").await;
    let preview = f.preview(params.clone()).await;
    let request = run_params(params, &preview, REQUEST);
    f.sql(BLOCK_NOTES);
    let answer = f.run(request.clone(), &yes).await;
    assert_eq!(answer["outcome"], "started");
    assert_eq!(f.state()[2], 0);
    f.sql("DROP TRIGGER leftovers_test_hold");
    let before = f.state();
    let f = f.restart().await;
    answer_project(&f.entorhinal, PROJECT, true);
    f.handler.module.test_removal_round(COMPUTER, vec![]).await;
    let status = f.status(REQUEST).await;
    assert_eq!(group(&status, "answers_local")["deleted"], 1);
    assert_eq!(group(&status, "notes")["status"], "project_exists");
    assert_eq!(f.state(), before);
    assert_eq!(f.run(request, &no_question).await, answer);
    let inputs = f.handler.removal_inputs.as_ref().unwrap();
    inputs
        .now
        .fetch_add(3 * DAYS_30 + 60_000, Ordering::Relaxed);
    assert_eq!(f.status(REQUEST).await["groups"], json!([]));
    assert!(leftovers::load(f.db(), COMPUTER, REQUEST)
        .unwrap()
        .is_none());
    assert_eq!(
        f.fixture
            .context()
            .query_row("SELECT count(*) FROM project_removal_groups", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn leftovers_command_samples_from_the_handler() {
    let f = Leftovers::new().await;
    let request = f.review("memories_local,notes").await;
    // Fix the opaque digest in the fixture, not the version in the reply.
    f.fixture
        .context()
        .execute(
            "UPDATE project_removal_reviews SET review_digest = ?1 WHERE review_digest = ?2",
            [
                SAMPLE_DIGEST,
                request["args"]["review_digest"].as_str().unwrap(),
            ],
        )
        .unwrap();
    let preview_args = params(PROJECT, SAMPLE_DIGEST, "memories_local,notes");
    let preview = f.preview(preview_args.clone()).await;
    let described = f
        .call("commands.describe", json!({}), &no_question)
        .await
        .unwrap();
    assert!(described["commands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["id"] == COMMAND && entry["subject"] == "project"));
    // Keep the command listing as it was when these replies were published.
    let mut original: cortexkit_role_user_commands::DescribeReply =
        serde_json::from_value(described).unwrap();
    original
        .commands
        .retain(|entry| entry.id != crate::user_commands::dreamer::RUN_ALL);
    let described = serde_json::to_value(
        cortexkit_role_user_commands::DescribeReply::new(original.commands).unwrap(),
    )
    .unwrap();
    answer_project(&f.entorhinal, PROJECT, true);
    let exists = f.preview(preview_args.clone()).await;
    answer_project(&f.entorhinal, PROJECT, false);
    let expired = f
        .preview(params(PROJECT, &"0".repeat(64), "memories_local,notes"))
        .await;
    let declined = f
        .run(
            run_params(preview_args.clone(), &preview, "sample-declined"),
            &|_, _| Box::pin(async { Err(OperatorConfirmError::Declined) }),
        )
        .await;
    let applied = f
        .run(run_params(preview_args, &preview, "sample-applied"), &yes)
        .await;
    let blocked = Leftovers::new().await;
    let blocked_args = blocked.review("memories_local,notes").await;
    let blocked_preview = blocked.preview(blocked_args.clone()).await;
    blocked.sql(BLOCK_NOTES);
    let started = blocked
        .run(
            run_params(blocked_args, &blocked_preview, "sample-started"),
            &yes,
        )
        .await;
    assert_eq!(preview["available"], true);
    assert_eq!(exists["reason"], "project_exists");
    assert_eq!(expired["reason"], "review_expired");
    assert_eq!(declined["outcome"], "approval_declined");
    assert_eq!(started["outcome"], "started");
    assert_eq!(applied["outcome"], "applied");
    let samples = BTreeMap::from([
        ("describe.json", described),
        ("preview.json", preview),
        ("preview-project-exists.json", exists),
        ("preview-review-expired.json", expired),
        ("run-applied.json", applied),
        ("run-declined.json", declined),
        ("run-started.json", started),
    ]);
    let output = std::env::var_os("MC_LEFTOVERS_DELETE_SAMPLES").map(std::path::PathBuf::from);
    let checked = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/mc-user-commands-leftovers-delete-v1");
    if let Some(output) = &output {
        fs::create_dir_all(output).unwrap();
    }
    let mut checksums = String::new();
    for (name, reply) in samples {
        let bytes = format!("{}\n", serde_json::to_string_pretty(&reply).unwrap());
        checksums.push_str(&format!("{:x}  {name}\n", Sha256::digest(bytes.as_bytes())));
        if let Some(output) = &output {
            fs::write(output.join(name), bytes).unwrap();
        } else {
            assert_eq!(
                fs::read_to_string(checked.join(name)).unwrap(),
                bytes,
                "{name}"
            );
        }
    }
    if let Some(output) = output {
        fs::write(output.join("SHA256SUMS"), checksums).unwrap();
    } else {
        assert_eq!(
            fs::read_to_string(checked.join("SHA256SUMS")).unwrap(),
            checksums
        );
    }
}
