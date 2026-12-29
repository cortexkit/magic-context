//! A candidate fact belongs to the memory profile whose summarizer
//! extracted it. The second turn offers and applies only facts under one of
//! its own profile's fact categories; the rest of the project's backlog
//! stays as it was, untried, for a session whose profile has the category.

use serde_json::{json, Value};

use super::workspace_tests::{authority, client, job, reply, store, CHILD, PROJECT};
use super::*;
use crate::memory_levels::Authority;
use crate::memory_profile::desk_tests;

/// A fact's state, attempts, reservation and reason.
type FactState = (String, i64, Option<String>, Option<String>);

fn fact_state(db: &ContextDb, id: i64) -> FactState {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT state, fact_attempts, reserved_stage_key, reason FROM memory_pending_facts WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
    })
}

fn untried() -> FactState {
    ("retryable".into(), 0, None, None)
}

/// The memories stored with `content`: their category id, tag and writing
/// profile.
fn stored(db: &ContextDb, content: &str) -> Vec<(String, String, Option<String>)> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT category, origin_category, origin_profile FROM memories WHERE content = ?1",
        )?
        .query_map([content], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
    .unwrap()
}

/// Add an earlier committed publication holding one fact under `tag` (id 2),
/// as a session of another profile's first turn leaves it.
fn earlier_fact(db: &ContextDb, tag: &str, content: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES ('earlier', ?1, 'other-head', 0, 0)",
            [PROJECT],
        )?;
        conn.execute(
            "INSERT INTO memory_pending_facts(id, project_path, publication_id, fact_index, category, content)
                 VALUES (2, ?1, 'earlier', 0, ?2, ?3)",
            rusqlite::params![PROJECT, tag, content],
        )
    })
    .unwrap();
}

/// A second-turn job of a session with the desk profile.
fn desk_job() -> Job {
    let context = desk_tests::context();
    let mut job = job(Some(Authority::from_context(&context).unwrap()));
    job.continuation.prompts =
        crate::summary::prompts::SummaryPrompts::for_context(Some(&context)).unwrap();
    job
}

/// The second turn's reply: a `new` decision for fact `id`.
fn new_for(id: i64) -> Value {
    json!({"result": {"step": "turn_two", "decisions": [
        {"action": "new", "fact_id": id, "check": "U settles it at [3]. Passes."}
    ]}})
}

const PERSON: &str = "Dana Reyes keeps the blue ledger.";
/// The name of the test desk pack, as a stage built by one of its sessions
/// records it.
const DESK_PACK: &str = "@test/memory-desk";

#[tokio::test]
async fn a_coding_second_turn_leaves_a_desk_fact_in_the_backlog_untried() {
    let (_dir, db, _, _) = store("ws-none");
    // The coding session's own fact is applied; the desk fact is neither
    // sent nor admitted, even if the reply names it.
    earlier_fact(&db, "PEOPLE", PERSON);
    let client = client(None, Some(reply(json!({"action": "new"}))));
    run(&client, &db, &job(Some(authority(None)))).await;
    let sends = client.sends.lock().unwrap();
    assert!(!sends.is_empty());
    for (_, request) in sends.iter() {
        let prompt = request.prompt.clone().unwrap_or_default();
        assert!(!prompt.contains(PERSON), "{prompt}");
    }
    assert!(stored(&db, PERSON).is_empty());
    assert_eq!(fact_state(&db, 2), untried());
    assert_eq!(fact_state(&db, 1).0, "applied");
}

#[tokio::test]
async fn a_desk_second_turn_leaves_a_coding_fact_in_the_backlog_untried() {
    let (_dir, db, _, _) = store("ws-none");
    // The fact `store` leaves is under a coding category; here it is an
    // earlier publication's, and this session's own publication has none.
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES ('coding', 'project', 'coding-head', 0, 0);
             UPDATE memory_pending_facts SET publication_id = 'coding' WHERE id = 1;",
        )
    })
    .unwrap();
    let client = client(None, Some(reply(json!({"action": "new"}))));
    let outcome = run(&client, &db, &desk_job()).await;
    assert_eq!(outcome, Outcome::NothingToSend);
    assert!(client.sends.lock().unwrap().is_empty());
    assert!(stored(&db, "Releases need two reviewers.").is_empty());
    assert_eq!(fact_state(&db, 1), untried());
}

#[tokio::test]
async fn a_fact_left_untried_is_applied_by_a_later_session_of_its_profile() {
    let (_dir, db, _, _) = store("ws-none");
    earlier_fact(&db, "PEOPLE", PERSON);
    let coding = client(None, Some(reply(json!({"action": "new"}))));
    run(&coding, &db, &job(Some(authority(None)))).await;
    assert_eq!(fact_state(&db, 2), untried());

    let desk = client(None, Some(new_for(2)));
    run(&desk, &db, &desk_job()).await;
    assert_eq!(
        stored(&db, PERSON),
        [(
            "test.desk:people".to_owned(),
            "PEOPLE".to_owned(),
            Some("@test/memory-desk".to_owned())
        )]
    );
    assert_eq!(fact_state(&db, 2).0, "applied");
}

/// A stage another session of the project left open after a restart,
/// reserving fact 1 under a desk category with one attempt spent and a reason
/// from an earlier try. Its request names the desk pack as the pack it was
/// built under, as stages record it now (one built before they did is
/// below). `state` is the stage's state,
/// `reply` the reply it recorded, `child` whether it names the child it was
/// sent in. It started long ago, so a stage nothing can reach would be given
/// up.
fn foreign_stage(
    state: &str,
    reply: Option<&str>,
    child: bool,
) -> (tempfile::TempDir, ContextDb, String) {
    let (dir, db, _, _) = store("ws-none");
    // Stage keys are claimed process-wide, so this one is the test's own.
    let stage = format!("desk-stage-{}", dir.path().display());
    let request = json!({
        "model": {"provider": "provider", "model": "model", "decision": "decision",
                  "outputTokens": 1000, "childHarness": "pi"},
        "factAttempts": {"1": 1},
        "items": [],
        "prompt": "Desk-only request: Dana keeps the blue ledger.",
        "memoryPack": DESK_PACK,
    });
    let reply = reply.map(|text| json!({"text": text, "lengthCapped": false}).to_string());
    db.with_connection(|conn| -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO memory_stage_attempts
                (stage_key, project_path, publication_id, run_attempt, stage, session_id, harness,
                 child_session_id, carrier, state, classification_watermark, request_json, reply_json, started_at)
             VALUES (?1, ?2, 'publication', 1, 'turn_two', 'desk-head', 'pi', ?3, 'ck-mc:runner',
                     ?4, 0, ?5, ?6, 0)",
            rusqlite::params![
                stage,
                PROJECT,
                child.then_some("desk-child"),
                state,
                request.to_string(),
                reply
            ],
        )?;
        conn.execute(
            "UPDATE memory_pending_facts
                SET category = 'PEOPLE', content = ?1, state = 'in_flight', reserved_stage_key = ?2,
                    fact_attempts = 1, reason = 'previous_reason'
              WHERE id = 1",
            rusqlite::params![PERSON, stage],
        )?;
        Ok(())
    })
    .unwrap();
    drop(db);
    let db = ContextDb::open(&dir.path().join("context.db")).unwrap();
    (dir, db, stage)
}

/// Everything about `stage` a recovery could change: the stage's state,
/// request (which counts its recovery visits) and reply, fact 1's state,
/// and how many decisions were recorded.
fn stage_snapshot(
    db: &ContextDb,
    stage: &str,
) -> ((String, String, Option<String>), FactState, i64) {
    let row = db.with_connection(|conn| {
        conn.query_row(
            "SELECT state, request_json, reply_json FROM memory_stage_attempts WHERE stage_key = ?1",
            [stage],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    });
    let receipts = db.with_connection(|conn| {
        conn.query_row("SELECT COUNT(*) FROM memory_decision_receipts", [], |row| {
            row.get(0)
        })
        .unwrap()
    });
    (row, fact_state(db, 1), receipts)
}

/// A runner whose every send to a child fails, with its outcome unknown or
/// refused outright, and counts the sends.
struct Failing {
    unknown: bool,
    sends: std::sync::Mutex<usize>,
}

impl crate::client::RunnerClient for Failing {
    async fn read(
        &self,
        _: &SessionRef,
        _: cortexkit_role_compaction::read::ReadRequest,
    ) -> Result<cortexkit_role_compaction::read::ReadPage, crate::client::ClientError> {
        unreachable!("turn two reads no transcript")
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: cortexkit_role_compaction::view::ApplyViewRequest,
    ) -> Result<cortexkit_role_compaction::view::ApplyViewAnswer, crate::client::ClientError> {
        unreachable!("turn two applies no view")
    }

    async fn applied_view(
        &self,
        _: &SessionRef,
    ) -> Result<cortexkit_role_compaction::view::AppliedViewAnswer, crate::client::ClientError>
    {
        unreachable!("turn two applies no view")
    }

    async fn send(
        &self,
        _: &SessionRef,
        _: cortexkit_role_llm_runner::send::SendRequest,
    ) -> Result<cortexkit_role_llm_runner::send::SendReply, crate::client::ClientError> {
        unreachable!("turn two sends only to children")
    }

    async fn send_child(
        &self,
        _: &crate::client::Child,
        _: cortexkit_role_llm_runner::send::SendRequest,
    ) -> Result<cortexkit_role_llm_runner::send::SendReply, crate::client::ClientError> {
        *self.sends.lock().unwrap() += 1;
        Err(if self.unknown {
            crate::client::ClientError::unanswered("no answer came back")
        } else {
            crate::client::ClientError::new("the runner is down")
        })
    }

    async fn child_result(
        &self,
        _: &crate::client::Child,
        _: cortexkit_role_llm_runner::run::RunResultRequest,
    ) -> Result<cortexkit_role_llm_runner::run::RunResult, crate::client::ClientError> {
        Err(crate::client::ClientError::new("no run"))
    }

    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        _: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        None
    }
}

/// A send another session made and this one recovers can carry a fact of a
/// profile this session doesn't have. Whatever the reply decided for it,
/// the stage is left exactly as it is, for a session of that profile: not
/// parsed, its fact neither filed nor handed back, its reservation and
/// reason kept.
#[tokio::test]
async fn a_recovered_send_of_another_profile_is_left_as_it_is() {
    for action in ["new", "abstain"] {
        let decided = json!({"result": {"step": "turn_two", "decisions": [
            {"action": action, "fact_id": 1, "check": "U settles it at [3]. Passes."}
        ]}});
        let (_dir, db, stage) = foreign_stage("replied", Some(&decided.to_string()), true);
        let before = stage_snapshot(&db, &stage);
        let client = client(None, None);
        let outcome = run(&client, &db, &job(Some(authority(None)))).await;
        assert_eq!(outcome, Outcome::NothingToSend, "{action}");
        assert!(client.sends.lock().unwrap().is_empty(), "{action}");
        assert!(stored(&db, PERSON).is_empty(), "{action}");
        assert_eq!(stage_snapshot(&db, &stage), before, "{action}");
    }
}

/// After a restart, a stage of another profile that was being sent is not
/// sent again: its request was built from that profile's prompts.
#[tokio::test]
async fn a_recovered_send_of_another_profile_is_not_sent_again() {
    let (_dir, db, stage) = foreign_stage("sending", None, true);
    let before = stage_snapshot(&db, &stage);
    let client = client(None, Some(reply(json!({"action": "new"}))));
    run(&client, &db, &job(Some(authority(None)))).await;
    assert!(client.sends.lock().unwrap().is_empty());
    assert!(stored(&db, PERSON).is_empty());
    assert_eq!(stage_snapshot(&db, &stage), before);
}

/// A reply of another profile's stage that can't be parsed spends no attempt
/// of its fact: this session can't tell what that profile would make of it.
#[tokio::test]
async fn a_malformed_reply_of_another_profile_spends_no_attempt() {
    let (_dir, db, stage) = foreign_stage("replied", Some("not a turn-two envelope"), true);
    let before = stage_snapshot(&db, &stage);
    run(&client(None, None), &db, &job(Some(authority(None)))).await;
    assert_eq!(
        stage_snapshot(&db, &stage).1,
        (
            "in_flight".into(),
            1,
            Some(stage.clone()),
            Some("previous_reason".into())
        )
    );
    assert_eq!(stage_snapshot(&db, &stage), before);
}

/// The other ways recovery ends a stage don't reach another profile's either:
/// a send whose outcome stays unknown is not counted toward giving it up, a
/// send the runner refuses doesn't charge it, and a stage whose child can't
/// be named is not given up however old it is.
#[tokio::test]
async fn recovery_never_gives_up_or_charges_a_stage_of_another_profile() {
    for unknown in [true, false] {
        let (_dir, db, stage) = foreign_stage("sending", None, true);
        let before = stage_snapshot(&db, &stage);
        let client = Failing {
            unknown,
            sends: Default::default(),
        };
        for _ in 0..=UNKNOWN_MAX_VISITS {
            run(&client, &db, &job(Some(authority(None)))).await;
        }
        assert_eq!(*client.sends.lock().unwrap(), 0, "unknown: {unknown}");
        assert_eq!(stage_snapshot(&db, &stage), before, "unknown: {unknown}");
    }
    let (_dir, db, stage) = foreign_stage("sending", None, false);
    let before = stage_snapshot(&db, &stage);
    run(&client(None, None), &db, &job(Some(authority(None)))).await;
    assert_eq!(stage_snapshot(&db, &stage), before);
}

/// Admission itself refuses a new row under a tag the writer's profile
/// files no facts under, whoever calls it. Otherwise the row would be filed
/// under the coding id the store upgrade froze for that tag, or under
/// `mc:unmapped` when it has none, and named as the writer profile's.
#[test]
fn admission_returns_a_fact_its_profile_does_not_declare_untried() {
    let desk = Authority::from_context(&desk_tests::context()).unwrap();
    let coding = authority(None);
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    for (authority, tag) in [
        (Some(&coding), "PEOPLE"),
        (None, "PEOPLE"),
        (Some(&desk), "ARCHITECTURE"),
        (Some(&coding), "NOT_A_CATEGORY"),
    ] {
        let key = format!("foreign:{tag}:{}", authority.is_some());
        let receipt = applier::admit(
            &mut conn,
            &Admission {
                key: &key,
                operation: "new",
                project: PROJECT,
                category: tag,
                content: "A fact of another profile.",
                source_session: "s1",
                memory_enabled: true,
                auto_promote: true,
                conflict_target: None,
                fact_id: 1,
                reservation: None,
                authority,
                owner: None,
                expires: None,
                line: None,
            },
        )
        .unwrap();
        assert_eq!(
            (receipt.state.as_str(), receipt.reason.as_str()),
            ("retryable", applier::NOT_IN_PROFILE),
            "{tag}"
        );
    }
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

/// A session's own fact is filed under the id its categories give the tag:
/// the view the session built for its memory context is the one source of
/// both the tags it may write and their ids. A lookup on the writer that
/// lacks the tag changes nothing; the row never lands under `mc:unmapped`.
#[tokio::test]
async fn a_new_fact_takes_its_id_from_the_sessions_categories_not_its_lookup() {
    let (_dir, db, _, _) = store("ws-none");
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_pending_facts SET category = 'PEOPLE', content = ?1 WHERE id = 1",
            [PERSON],
        )
    })
    .unwrap();
    let mut desk = desk_job();
    desk.authority
        .as_mut()
        .unwrap()
        .category_ids
        .remove("PEOPLE");
    let client = client(None, Some(reply(json!({"action": "new"}))));
    let outcome = run(&client, &db, &desk).await;
    assert_eq!(outcome, Outcome::Resolved);
    assert_eq!(
        stored(&db, PERSON),
        [(
            "test.desk:people".to_owned(),
            "PEOPLE".to_owned(),
            Some("@test/memory-desk".to_owned())
        )]
    );
}

/// A desk session whose chosen pack can't be written with here (its stored
/// lookup is partial or missing, or the pack it names is gone) runs no
/// second turn: nothing is sent, no fact is filed under the desk ids or under
/// the coding ones the bundled fallback has, and every fact stays as it was.
#[tokio::test]
async fn a_session_whose_pack_cant_be_written_with_sends_and_saves_nothing() {
    const CODING_FACT: &str = "Releases need two reviewers.";
    for (shape, context) in desk_tests::unwritable_contexts() {
        let (_dir, db, _, _) = store("ws-none");
        earlier_fact(&db, "PEOPLE", PERSON);
        let mut job = job(Authority::from_context(&context));
        job.continuation.prompts =
            crate::summary::prompts::SummaryPrompts::for_context(Some(&context)).unwrap();
        let before = (fact_state(&db, 1), fact_state(&db, 2));
        let decided = json!({"result": {"step": "turn_two", "decisions": [
            {"action": "new", "fact_id": 1, "check": "U settles it at [3]. Passes."},
            {"action": "new", "fact_id": 2, "check": "U settles it at [3]. Passes."}
        ]}});
        let client = client(None, Some(decided));
        let outcome = run(&client, &db, &job).await;
        assert_eq!(outcome, Outcome::Skipped("memory_refused"), "{shape}");
        assert!(client.sends.lock().unwrap().is_empty(), "{shape}");
        assert!(stored(&db, PERSON).is_empty(), "{shape}");
        assert!(stored(&db, CODING_FACT).is_empty(), "{shape}");
        assert_eq!((fact_state(&db, 1), fact_state(&db, 2)), before, "{shape}");
    }
}

/// The current coding memory context, as Setup resolves it for a project of
/// the software domain.
fn coding_context() -> crate::memory_profile::MemoryContext {
    let mut answer = desk_tests::project_reply("@cortexkit/domain-software");
    crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::Answer(
            serde_json::from_value(answer["result"].take()).unwrap(),
        ),
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    )
}

/// The stage row as recovery could change it: state, request and reply.
fn stage_row_now(db: &ContextDb, stage: &str) -> (String, String, Option<String>) {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT state, quote(request_json), reply_json FROM memory_stage_attempts WHERE stage_key = ?1",
            [stage],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    })
}

/// A stage that carried no fact, only classification items to score, is
/// its pack's as much as one with facts: its prompt is that pack's, and the
/// memory it scores is filed under that pack's category. A coding session
/// leaves another pack's scoring-only stage exactly as it is.
#[tokio::test]
async fn a_scoring_only_stage_of_another_pack_is_left_as_it_is() {
    let (_dir, db, stage) = foreign_stage("sending", None, true);
    db.with_connection(|conn| -> rusqlite::Result<()> {
        conn.execute_batch(
            "DELETE FROM memory_pending_facts WHERE id = 1;
             UPDATE memories SET category = 'test.desk:people', origin_category = 'PEOPLE' WHERE id = 1;",
        )?;
        conn.execute(
            "INSERT INTO memory_classification_items(enqueue_sequence, project_path, memory_id, saved_revision,
                                                     source_session_id, tool_call_part_id, save_ordinal, excerpt)
             VALUES (42, ?1, 1, 1, 'desk', 'call', 1, 'The person said Asha keeps the ledger.')",
            [PROJECT],
        )?;
        conn.execute(
            "UPDATE memory_stage_attempts
                SET classification_watermark = 42,
                    request_json = json_set(request_json, '$.factAttempts', json('{}'), '$.items', json('[42]'))
              WHERE stage_key = ?1",
            [&stage],
        )?;
        Ok(())
    })
    .unwrap();
    let before = stage_row_now(&db, &stage);
    let client = client(
        None,
        Some(json!({"result": {"step": "turn_two", "decisions": [],
                    "scores": [{"item": 42, "importance": 73, "class": "durable"}]}})),
    );
    run(&client, &db, &job(None)).await;

    let sends = client.sends.lock().unwrap();
    assert!(
        sends
            .iter()
            .all(|(child, _)| child.session.session != "desk-child"),
        "the desk stage was sent again"
    );
    assert_eq!(stage_row_now(&db, &stage), before);
}

/// A stage that records no pack was built before stages recorded one, when
/// the bundled coding pack was the only pack. It records no process either,
/// so it was built by an earlier module process: no chat reattaches it, its
/// owner included. Its saved reply names no pack digest to check it against,
/// so a module start releases it.
#[tokio::test]
async fn a_stage_that_records_no_pack_counts_as_the_coding_packs() {
    let legacy = |state: &str, reply: Option<&str>| {
        let (dir, db, stage) = foreign_stage(state, reply, true);
        db.with_connection(|conn| -> rusqlite::Result<()> {
            conn.execute(
                "UPDATE memory_pending_facts
                    SET category = 'CONSTRAINTS', content = 'The old branch needs its own sign-off.'
                  WHERE id = 1",
                [],
            )?;
            conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_remove(request_json, '$.memoryPack')
                  WHERE stage_key = ?1",
                [&stage],
            )?;
            Ok(())
        })
        .unwrap();
        (dir, db, stage)
    };

    let (_dir, db, stage) = legacy("sending", None);
    let before = stage_snapshot(&db, &stage);
    let desk = client(None, Some(new_for(1)));
    let owner = SessionRef::new("runner", "pi", "desk-head");
    let desk_owner = Job {
        owner: owner.clone(),
        ..desk_job()
    };
    run(&desk, &db, &desk_owner).await;
    assert!(desk.sends.lock().unwrap().is_empty());
    assert_eq!(stage_snapshot(&db, &stage), before);
    let coding = client(None, Some(new_for(1)));
    let coding_job = job(Some(authority(None)));
    for owner in [coding_job.owner.clone(), owner] {
        run(
            &coding,
            &db,
            &Job {
                owner,
                ..coding_job.clone()
            },
        )
        .await;
        assert!(coding.sends.lock().unwrap().is_empty());
        assert_eq!(stage_snapshot(&db, &stage), before);
    }

    let replied = new_for(1).to_string();
    let (_dir, db, stage) = legacy("replied", Some(&replied));
    db.with_connection(release_at_restart).unwrap();
    assert_eq!(fact_state(&db, 1).0, "retryable");
    assert_eq!(stage_row_now(&db, &stage).0, RELEASED_AT_RESTART);
}

/// Every coding session records one pack name, so a coding stage is
/// recovered by any coding session, whatever version of the pack either
/// pinned: a session without a memory context, one whose context an older
/// build stored with the coding pack at 1.0.0, and a current one. A stage a
/// session under that older pin built is recovered by a current session.
#[tokio::test]
async fn a_stage_built_under_an_older_coding_pin_is_recovered_by_a_current_session() {
    use crate::memory_categories::Categories;
    let current = coding_context();
    let mut older = current.clone();
    older.profile.version = Some("1.0.0".into());
    older.profile.digest = Some("f".repeat(64));
    let names = [
        Categories::bundled().pack().map(str::to_owned),
        Categories::of_context(&current).pack().map(str::to_owned),
        Categories::of_context(&older).pack().map(str::to_owned),
    ];
    assert!(names[0].is_some());
    assert!(names.iter().all(|name| *name == names[0]), "{names:?}");

    let (_dir, db, _, _) = store("ws-none");
    db.with_connection(|conn| {
        // The pack version is old, but the runner can still remember this recent conversation.
        conn.execute(
            "UPDATE memory_publications SET committed_at = ?1",
            [crate::memory_writes::now_ms()],
        )
    })
    .unwrap();
    let unanswered = Failing {
        unknown: true,
        sends: Default::default(),
    };
    run(&unanswered, &db, &job(Authority::from_context(&older))).await;
    assert_eq!(*unanswered.sends.lock().unwrap(), 1);
    let (stage, pack, send): (String, Option<String>, String) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT stage_key, json_extract(request_json, '$.memoryPack'),
                        COALESCE(json_extract(request_json, '$.transportSendId'), stage_key)
                 FROM memory_stage_attempts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .unwrap();
    assert_eq!(pack, names[0]);

    let client = client(None, Some(reply(json!({"action": "new"}))));
    run(&client, &db, &job(Some(authority(None)))).await;
    assert_eq!(
        client.sends.lock().unwrap().first().unwrap().1.send_id,
        send
    );
    assert_eq!(fact_state(&db, 1).0, "applied");
    assert_ne!(stage_row_now(&db, &stage).0, "sending");
}

/// What recovery decides by is the stage's own row. When its request can't
/// be read (not JSON, or not text at all), nothing is known about the
/// stage: it is left for a later pass, with nothing sent and no visit
/// counted toward giving it up.
#[tokio::test]
async fn a_stage_whose_request_cant_be_read_is_left_without_a_visit() {
    for unreadable in ["'not json'", "X'00ff'"] {
        let (_dir, db, stage) = foreign_stage("sending", None, true);
        db.with_connection(|conn| -> rusqlite::Result<()> {
            conn.execute(
                "UPDATE memory_pending_facts SET category = 'CONSTRAINTS' WHERE id = 1",
                [],
            )?;
            conn.execute(
                &format!(
                    "UPDATE memory_stage_attempts SET request_json = {unreadable} WHERE stage_key = ?1"
                ),
                [&stage],
            )?;
            Ok(())
        })
        .unwrap();
        let before = stage_row_now(&db, &stage);
        let client = Failing {
            unknown: true,
            sends: Default::default(),
        };
        for _ in 0..=UNKNOWN_MAX_VISITS {
            run(&client, &db, &job(Some(authority(None)))).await;
        }
        assert_eq!(*client.sends.lock().unwrap(), 0, "{unreadable}");
        assert_eq!(stage_row_now(&db, &stage), before, "{unreadable}");
        assert_eq!(fact_state(&db, 1).0, "in_flight", "{unreadable}");
    }
}

/// Stored requests that aren't JSON: text, a BLOB, and a BLOB whose first
/// byte makes SQLite take it for its binary JSON (an object one byte long)
/// though the byte that follows is no member.
const NOT_JSON: [&str; 3] = ["'not json'", "X'FE'", "X'1C01'"];

/// The children `client` sent to, in order.
fn children(client: &crate::summary::run::session_class_tests::Client) -> Vec<String> {
    client
        .sends
        .lock()
        .unwrap()
        .iter()
        .map(|(child, _)| child.session.session.clone())
        .collect()
}

/// The classification items the second turn of `publication` sent, as its
/// stored request lists them.
fn items_sent(db: &ContextDb, publication: &str) -> Option<String> {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT json_extract(request_json, '$.items') FROM memory_stage_attempts
              WHERE publication_id = ?1 AND stage = 'turn_two'",
            [publication],
            |row| row.get(0),
        )
    })
    .unwrap()
}

/// A stage left for a later pass holds back nothing else: a fresh
/// publication's second turn still sends its own fact and the project's
/// pending scoring item next to a stage whose request can't be read, or one
/// of a pack this session doesn't have, and leaves that stage as it was.
/// An item's sends are counted from the requests of every second-turn stage
/// of the project; a request that isn't JSON counts as carrying none,
/// instead of failing the count and with it the turn.
#[tokio::test]
async fn a_stage_left_for_a_later_pass_holds_back_no_fresh_turn() {
    let other_pack = "json_set(request_json, '$.memoryPack', 'future:unknown')";
    for request in NOT_JSON.into_iter().chain([other_pack]) {
        let (_dir, db, stage) = foreign_stage("sending", None, true);
        db.with_connection(|conn| -> rusqlite::Result<()> {
            conn.execute_batch(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                     VALUES ('fresh', 'project', 'head', 2, 1);
                 INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
                     VALUES ('project', 'fresh', 0, 'CONSTRAINTS', 'Submit the release form by Tuesday.');
                 INSERT INTO memory_classification_items(enqueue_sequence, project_path, memory_id, saved_revision,
                                                         source_session_id, tool_call_part_id, save_ordinal, excerpt)
                     VALUES (42, 'project', 1, 1, 'desk', 'call', 1, 'The person said Asha keeps the ledger.');",
            )?;
            conn.execute(
                &format!(
                    "UPDATE memory_stage_attempts SET request_json = {request} WHERE stage_key = ?1"
                ),
                [&stage],
            )?;
            Ok(())
        })
        .unwrap();
        let before = (stage_row_now(&db, &stage), fact_state(&db, 1));
        let client = client(None, Some(new_for(2)));
        let mut fresh = job(None);
        fresh.continuation.publication_id = "fresh".into();

        assert_eq!(
            run(&client, &db, &fresh).await,
            Outcome::Resolved,
            "{request}"
        );
        assert_eq!(children(&client), [CHILD], "{request}");
        assert_eq!(
            items_sent(&db, "fresh").as_deref(),
            Some("[42]"),
            "{request}"
        );
        assert_eq!(fact_state(&db, 2).0, "applied", "{request}");
        assert_eq!(
            (stage_row_now(&db, &stage), fact_state(&db, 1)),
            before,
            "{request}"
        );
    }
}

/// The count of an item's sends reads the requests of the project's
/// finished stages too, whichever publication they belonged to. One whose
/// request isn't JSON counts as carrying no item, and the next publication
/// sends its fact and the item as it does next to a readable request.
#[tokio::test]
async fn a_finished_stage_whose_request_isnt_json_counts_no_item_sends() {
    let readable = r#"'{"memoryPack": "future:unknown", "items": []}'"#;
    for stored in [readable].into_iter().chain(NOT_JSON) {
        let (_dir, db, memory, _) = store("ws-none");
        db.with_connection(|conn| {
            conn.execute_batch(&format!(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                     VALUES ('other', 'project', 'other-head', 2, 1);
                 INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage,
                                                   session_id, harness, child_session_id, carrier, state,
                                                   classification_watermark, request_json, started_at)
                     VALUES ('finished', 'project', 'other', 1, 'turn_two', 'other-head', 'pi', 'other-child',
                             'ck-mc:runner', 'resolved', 0, {stored}, 1);
                 INSERT INTO memory_classification_items(enqueue_sequence, project_path, memory_id, saved_revision,
                                                         source_session_id, tool_call_part_id, save_ordinal, excerpt)
                     VALUES (42, 'project', {memory}, 1, 'head', 'call', 1, 'A release entry from the agent.');"
            ))
        })
        .unwrap();
        let client = client(None, Some(reply(json!({"action": "new"}))));

        assert_eq!(
            run(&client, &db, &job(None)).await,
            Outcome::Resolved,
            "{stored}"
        );
        assert_eq!(children(&client), [CHILD], "{stored}");
        assert_eq!(
            items_sent(&db, "publication").as_deref(),
            Some("[42]"),
            "{stored}"
        );
    }
}

/// The set of stages in work is process-wide, and every test store holds the
/// same stage keys. Work on one store's stage must not make another store's
/// recovery skip its own stage of the same key; the same store's still does.
#[test]
fn work_on_one_stores_stage_does_not_hide_another_stores_stage_of_the_same_key() {
    let (_dir_a, a, _, _) = store("ws-none");
    let (_dir_b, b, _, _) = store("ws-none");
    let held = super::Working::claim(&a, "stage").expect("the first claim holds");
    // Twice: a refused claim must not release the holder's.
    assert!(super::Working::claim(&a, "stage").is_none());
    assert!(super::Working::claim(&a, "stage").is_none());
    let other = super::Working::claim(&b, "stage");
    assert!(other.is_some(), "another store's stage was hidden");
    drop(held);
    assert!(super::Working::claim(&a, "stage").is_some());
}
