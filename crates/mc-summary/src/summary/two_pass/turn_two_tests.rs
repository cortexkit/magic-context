use super::*;

pub(super) fn coding_choice() -> crate::memory_profile::MemoryContext {
    let reply = crate::memory_profile::desk_tests::project_reply("@cortexkit/domain-software");
    crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::Answer(
            serde_json::from_value(reply["result"].clone()).unwrap(),
        ),
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    )
}

fn other_choice_with_the_same_tags() -> crate::memory_profile::MemoryContext {
    let mut profile = crate::memory_profile::bundled_swe().unwrap();
    profile.name = "@test/memory-filing".into();
    profile.digest = "901c".repeat(16);
    profile.body["default_for"] = json!([]);
    for category in profile.body["categories"].as_array_mut().unwrap() {
        if category["tag"] == "CONSTRAINTS" {
            category["id"] = json!("filing:constraints");
        }
    }
    let mut context = coding_choice();
    context.profile.name = Some(profile.name.clone());
    context.profile.digest = Some(profile.digest.clone());
    context
        .category_ids
        .as_mut()
        .unwrap()
        .insert("CONSTRAINTS".into(), "filing:constraints".into());
    crate::memory_profile::install(profile);
    context
}

#[tokio::test(start_paused = true)]
async fn live_turn_two_rechecks_the_pack_after_its_reply_and_counts_skips() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};

    for (state, counter) in [
        ("blocked", "facts_pack_refused"),
        ("unavailable", "facts_pack_refused"),
        ("changed", "facts_pack_changed"),
    ] {
        let (_dir, db, mut job) = store_with_candidates();
        let db = Arc::new(db);
        let text = json!({"result":{"step":"turn_two","decisions":[
            {"fact_id":1,"action":"new","check":"new fact"},
            {"fact_id":2,"action":"new","check":"new fact"}
        ]}})
        .to_string();
        let mut client = Client::new(vec![active()], vec![completed(text)]);
        client.hold_result = true;
        let client = Arc::new(client);
        let writer = crate::search::background::Background::new(
            client.clone(),
            db.path.clone(),
            db.message_index.clone(),
        );
        let record = crate::summary::telemetry::Record::start(
            writer.historian_writer(),
            job.owner.clone(),
            None,
        );
        record.published(
            &Default::default(),
            &[],
            0,
            Some(&job.continuation.publication_id),
        );
        job.continuation.telemetry = Some(record);
        let live = Live::default();
        let mut run = tokio::spawn({
            let (client, db, live) = (client.clone(), db.clone(), live.clone());
            async move { run_live(client.as_ref(), &db, &job, Arc::default(), live).await }
        });
        tokio::select! {
            _ = client.read_started.notified() => {},
            result = &mut run => panic!("the turn must be waiting for its reply: {result:?}"),
        }
        let context = if state == "changed" {
            other_choice_with_the_same_tags()
        } else {
            let mut context = coding_choice();
            context.profile.state = state.into();
            context
        };
        live.update(
            &context,
            crate::memory_levels::Authority::from_context(&context).as_ref(),
        );
        client.result_release.notify_one();
        assert_eq!(
            run.await.unwrap(),
            Outcome::Skipped(RELEASED_ON_PACK_CHANGE)
        );
        writer.historian_idle().await.unwrap().unwrap();
        db.with_connection(|conn| {
            let memories: i64 = conn.query_row("SELECT count(*) FROM memories", [], |row| row.get(0)).unwrap();
            assert_eq!(memories, 0, "{state}");
            let retryable: i64 = conn.query_row("SELECT count(*) FROM memory_pending_facts WHERE state='retryable' AND reason=?1 AND fact_attempts=1", [RELEASED_ON_PACK_CHANGE], |row| row.get(0)).unwrap();
            assert_eq!(retryable, 2, "{state}");
            let counted: i64 = conn.query_row("SELECT json_extract(facts_by_category_json, ?1) FROM historian_runs", [format!("$.{counter}")], |row| row.get(0)).unwrap();
            assert_eq!(counted, 2, "{state}");
        });
    }
}

#[tokio::test(start_paused = true)]
async fn a_dispatched_turn_two_releases_on_pack_change_before_applying_the_reply() {
    assert_dispatched_turn_two_releases(other_choice_with_the_same_tags()).await;
}

#[tokio::test(start_paused = true)]
async fn a_dispatched_turn_two_releases_on_reader_change_before_applying_the_reply() {
    let context = coding_choice();
    let live = Live::default();
    let expected = Expected::from_prompts(&crate::summary::prompts::SummaryPrompts::bundled());
    let before = live.read().reader_digest.clone();
    live.update(
        &context,
        crate::memory_levels::Authority::from_context(&context).as_ref(),
    );
    assert!(live.read().refusal(&expected).is_none());
    assert_ne!(before, live.read().reader_digest);
    assert_dispatched_turn_two_releases(context).await;
}

async fn assert_dispatched_turn_two_releases(context: crate::memory_profile::MemoryContext) {
    use crate::summary::run::never_ran_tests::{active, completed, Client};

    let (_dir, db, job) = store_with_candidates();
    let reply = json!({"result":{"step":"turn_two","decisions":[
        {"fact_id":1,"action":"new","check":"new fact"},
        {"fact_id":2,"action":"new","check":"new fact"},
    ]}})
    .to_string();
    let mut client = Client::new(vec![active()], vec![completed(reply)]);
    client.hold_result = true;
    let live = Live::default();
    let mut turn = Box::pin(run_live(&client, &db, &job, Arc::default(), live.clone()));
    tokio::select! {
        () = client.read_started.notified() => {},
        result = &mut turn => panic!("the turn must be waiting for its reply: {result:?}"),
    }
    live.update(
        &context,
        crate::memory_levels::Authority::from_context(&context).as_ref(),
    );
    client.result_release.notify_one();
    turn.await;
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    let (facts, stages) = ledger(&db);
    assert_eq!(facts, vec![("retryable".into(), 1, None); 2]);
    assert_eq!(stages, [RELEASED_ON_PACK_CHANGE]);
    let journaled: i64 = db.with_connection(|conn| conn.query_row(
        "SELECT count(*) FROM memory_stage_attempts WHERE stage = 'turn_two' AND reply_json IS NOT NULL", [], |row| row.get(0),
    )).unwrap();
    assert_eq!(journaled, 0, "a stale active reply must not be journaled");
}

#[tokio::test]
async fn a_new_second_turn_cannot_send_facts_from_the_previous_pack() {
    let (_dir, db, job) = store_with_candidates();
    let client = crate::summary::run::never_ran_tests::Client::new(
        vec![crate::summary::run::never_ran_tests::active()],
        vec![],
    );
    let live = Live::default();
    let context = other_choice_with_the_same_tags();
    live.update(
        &context,
        crate::memory_levels::Authority::from_context(&context).as_ref(),
    );
    assert_eq!(
        run_live(&client, &db, &job, Arc::default(), live).await,
        Outcome::Skipped("memory_pack_changed")
    );
    assert!(client.sends.lock().unwrap().is_empty());
    let pending = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT count(*) FROM memory_pending_facts WHERE state='retryable'",
                [],
                |row| row.get::<_, i64>(0),
            )
        })
        .unwrap();
    assert_eq!(pending, 2);
}

#[tokio::test]
async fn backlog_uses_the_source_digest_and_leaves_other_packs_pending() {
    let (_dir, db, job) = store_with_candidates();
    let prompts = &job.continuation.prompts;
    let rows = [
        ("legacy-coding", json!({})),
        ("exact", json!({"memoryPackDigest":prompts.digest})),
        (
            "other-version",
            json!({"memoryPack":prompts.categories.pack(), "memoryPackDigest":"other-digest"}),
        ),
        (
            "legacy-catalog",
            json!({"memoryPack":"@someone/memory-elsewhere"}),
        ),
    ];
    db.with_connection(|conn| -> rusqlite::Result<()> {
        for (index, (id, request)) in rows.iter().enumerate() {
            conn.execute(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES(?1,'project','head',?2,0)", params![id, index as i64 + 2],
            )?;
            conn.execute(
                "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,
                   session_id,harness,carrier,state,request_json,started_at)
                 VALUES(?1,'project',?1,1,'turn_one','head','pi','ck-mc:runner','published',?2,0)",
                params![id, request.to_string()],
            )?;
            conn.execute(
                "INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content)
                 VALUES('project',?1,0,'CONSTRAINTS','The same tag can name different categories.')", [id],
            )?;
        }
        Ok(())
    }).unwrap();
    let selected = LIVE_PACK
        .scope(Live::default(), async { turn_facts(&db, &job).unwrap() })
        .await;
    let backlog: Vec<_> = selected
        .iter()
        .map(|fact| fact.publication.as_str())
        .filter(|id| *id != job.continuation.publication_id)
        .collect();
    assert_eq!(backlog, ["legacy-coding", "exact"]);
    let pending = db.with_connection(|conn| conn.query_row(
        "SELECT count(*) FROM memory_pending_facts WHERE publication_id IN ('other-version','legacy-catalog') AND state='retryable'",
        [], |row| row.get::<_, i64>(0),
    )).unwrap();
    assert_eq!(pending, 2);
}

fn job(child_harness: &str) -> Job {
    Job {
        owner: SessionRef::new("runner", "pi", "head"),
        project: "project".into(),
        project_root: Some("/project".into()),
        continuation: Continuation {
            telemetry: None,
            prompts: crate::summary::prompts::SummaryPrompts::bundled(),
            keep_child: false,
            child: Child {
                session: SessionRef::new("runner", child_harness, "summary-child"),
                project_root: Some("/project".into()),
            },
            model: ModelRef::new("provider", "model"),
            decision_id: "decision".into(),
            output_tokens: 1_000,
            history: None,
            language: None,
            publication_id: "publication".into(),
        },
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority: None,
        agent_id: None,
    }
}

fn stored(carrier: &Carrier) -> StageRow {
    StageRow {
        project: carrier.project.clone().unwrap_or_default(),
        session: carrier.owner.clone(),
        harness: carrier.harness.clone(),
        carrier: carrier.name(),
        child: Some(carrier.child.clone()),
        started_at: 0,
        request: json!({"model": carrier.stage_model_json()}),
        reply: None,
        state: "reserved".into(),
    }
}

/// A fact check runs in a child of its own, attributed before its first send
/// to the session the summary serves, that session's agent and its project;
/// turn two continues the first turn's child and adds no fact. A stage
/// recovered for another session of the project names that session and no
/// agent, since the recovering job knows only its own session's.
#[tokio::test]
async fn a_check_child_is_attributed_to_its_head_and_turn_two_adds_no_fact() {
    use crate::attribution::Purpose;
    use crate::summary::run::session_class_tests::Client;
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let mut job = job("opencode2");
    job.agent_id = Some("agent_head".into());
    let carrier = Carrier::of(&job);
    let client = Client::new(false);
    carrier
        .send(&client, &db, &carrier.child, "turn-two", "prompt", "system")
        .await
        .unwrap();
    assert!(crate::attribution::test_support::rows(&db).is_empty());
    carrier
        .send(
            &client,
            &db,
            "head:mc-check:0123",
            "check",
            "prompt",
            "system",
        )
        .await
        .unwrap();
    let rows = crate::attribution::test_support::rows(&db);
    assert_eq!(rows.len(), 1);
    let fact: Value = serde_json::from_str(&rows[0].1).unwrap();
    assert_eq!(
        fact["subject"],
        json!({"kind": "session", "runner": "runner", "harness": "opencode2", "session": "head:mc-check:0123"})
    );
    assert_eq!(
        fact["parent"],
        json!({"kind": "session", "runner": "runner", "harness": "pi", "session": "head"})
    );
    assert_eq!(fact["alfonso"], "agent_head");
    assert_eq!(fact["project_id"], "project");
    assert_eq!(fact["workload"], "summary");
    assert_eq!(fact["task"], "magic-context.summary");

    let mut own =
        Carrier::from_stage(&stored(&carrier), carrier.project_root.clone(), false).unwrap();
    own.attribute_for(&job);
    assert_eq!(own.purpose(), carrier.purpose());
    let mut row = stored(&carrier);
    row.session = "other-head".into();
    let mut other = Carrier::from_stage(&row, carrier.project_root.clone(), false).unwrap();
    other.attribute_for(&job);
    assert_eq!(
        other.purpose(),
        Purpose::summary(
            &SessionRef::new("runner", "pi", "other-head"),
            None,
            Some("project")
        )
    );
}

#[test]
fn turn_two_recovery_preserves_the_child_harness() {
    let carrier = Carrier::of(&job("opencode2"));
    let row = stored(&carrier);
    assert_eq!(row.harness, "pi");
    let recovered = Carrier::from_stage(&row, carrier.project_root.clone(), false).unwrap();
    assert_eq!(recovered.harness, "pi");
    assert_eq!(
        recovered.child(&recovered.child).session,
        SessionRef::new("runner", "opencode2", "summary-child")
    );
    assert_eq!(recovered.child("check-child").session.harness, "opencode2");
}

#[test]
fn turn_two_recovery_reads_a_persisted_child_harness() {
    let mut row = stored(&Carrier::of(&job("pi")));
    row.request["model"]["childHarness"] = json!("opencode2");
    let recovered = Carrier::from_stage(&row, Some("/project".into()), false).unwrap();
    assert_eq!(recovered.harness, "pi");
    assert_eq!(
        recovered.child(&recovered.child).session.harness,
        "opencode2"
    );
}

#[test]
fn turn_two_recovery_defaults_legacy_rows_to_the_owner_harness() {
    let mut row = stored(&Carrier::of(&job("pi")));
    row.request["model"]
        .as_object_mut()
        .unwrap()
        .remove("childHarness");
    let recovered = Carrier::from_stage(&row, Some("/project".into()), false).unwrap();
    assert_eq!(recovered.harness, "pi");
    assert_eq!(recovered.child(&recovered.child).session.harness, "pi");
}

#[test]
fn turn_two_child_harness_does_not_change_check_keys_or_reported_profiles() {
    let same_harness = Carrier::of(&job("pi"));
    let other_harness = Carrier::of(&job("opencode2"));
    let check = Check {
        kind: gates::CheckKind::Disproof,
        operands: vec![gates::Operand {
            id: "memory:1@1:1".into(),
            text: "Ask before pushing.".into(),
        }],
        pairs: Vec::new(),
        input: "Releases need two reviewers.".into(),
    };
    let profile = json!({
        "provider": "provider", "model": "model", "variant": null,
        "decision": "decision", "outputTokens": 1_000, "language": null,
    });
    assert_eq!(same_harness.model_json().to_string(), profile.to_string());
    assert_eq!(other_harness.model_json().to_string(), profile.to_string());
    assert_eq!(
        gates::check_key("decision", &check, &same_harness.model_json()),
        gates::check_key("decision", &check, &other_harness.model_json())
    );
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE memory_stage_attempts (
             stage_key TEXT, reply_json TEXT, reported_profile_json TEXT, state TEXT);
         INSERT INTO memory_stage_attempts(stage_key, state) VALUES ('same', 'sending'), ('other', 'sending');",
    )
    .unwrap();
    let reply = run::Reply {
        text: "reply".into(),
        length_capped: false,
        steps: None,
    };
    record_reply(&conn, "same", &same_harness, &reply).unwrap();
    record_reply(&conn, "other", &other_harness, &reply).unwrap();
    let profiles: Vec<String> = conn
        .prepare("SELECT reported_profile_json FROM memory_stage_attempts ORDER BY stage_key")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(profiles, vec![profile.to_string(), profile.to_string()]);
}

#[tokio::test]
async fn session_class_turn_two_and_recovered_stages_omit_label_but_fresh_checks_include_it() {
    use crate::runner_capabilities::SessionRetention;
    use crate::summary::run::session_class_tests::Client;
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let carrier = Carrier::of(&job("opencode2"));
    let row = stored(&carrier);
    let request_before = serde_json::to_vec(&row.request).unwrap();
    let expected_model = json!({
        "provider": "provider", "model": "model", "variant": null,
        "decision": "decision", "outputTokens": 1_000, "language": null,
    });
    let mut expected_stage_model = expected_model.clone();
    expected_stage_model["childHarness"] = json!("opencode2");
    assert_eq!(row.request, json!({"model": expected_stage_model}));
    let model_before = carrier.model_json();
    let check = Check {
        kind: gates::CheckKind::Disproof,
        operands: vec![gates::Operand {
            id: "memory:1@1:1".into(),
            text: "Ask before pushing.".into(),
        }],
        pairs: vec![],
        input: "Releases need two reviewers.".into(),
    };
    let key_before = gates::check_key("decision", &check, &expected_model);
    for declares in [true, false] {
        let mut client = Client::new(declares);
        client.retention = declares.then_some(SessionRetention { max_days: Some(30) });
        carrier
            .send(&client, &db, &carrier.child, "turn-two", "prompt", "system")
            .await
            .unwrap();
        let recovered = Carrier::from_stage(&row, carrier.project_root.clone(), false).unwrap();
        recovered
            .send(
                &client,
                &db,
                &recovered.child,
                "stored-stage",
                "prompt",
                "system",
            )
            .await
            .unwrap();
        recovered
            .send(
                &client,
                &db,
                "check-child",
                "stored-check",
                "prompt",
                "system",
            )
            .await
            .unwrap();
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 3);
        assert!(sends[..2]
            .iter()
            .all(|(_, request)| request.session_class.is_none()));
        assert_eq!(
            sends[2].1.session_class.as_deref(),
            declares.then_some("summary")
        );
        // Storage policy follows the class label: only a fresh check's
        // creating send carries one, here the policy of a child that is
        // not kept, as the job's first turn chose.
        assert!(sends[..2]
            .iter()
            .all(|(_, request)| request.retention_policy.is_none()));
        assert_eq!(
            sends[2].1.retention_policy,
            declares.then(|| SessionRetention { max_days: Some(30) }.keep_none())
        );
        assert_eq!(serde_json::to_vec(&row.request).unwrap(), request_before);
        assert_eq!(recovered.model_json(), model_before);
        assert_eq!(
            gates::check_key("decision", &check, &recovered.model_json()),
            key_before
        );
        assert!(!String::from_utf8(request_before.clone())
            .unwrap()
            .contains("session_class"));
    }
}

/// Check children, fresh or reattached from a stored stage, are kept the way
/// the first turn's child was; turn two adds nothing to the child it reuses.
#[tokio::test]
async fn check_children_are_kept_as_the_first_turn_chose() {
    use crate::runner_capabilities::SessionRetention;
    use crate::summary::run::session_class_tests::Client;
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    for (keep, policy) in [
        (
            true,
            json!({"keep": {"days": 7}, "archive_after_days": 0, "backup": false, "request_dumps": false}),
        ),
        (
            false,
            json!({"keep": "none", "archive_after_days": 0, "backup": false, "request_dumps": false}),
        ),
    ] {
        let mut job = job("pi");
        job.continuation.keep_child = keep;
        let carrier = Carrier::of(&job);
        let row = stored(&carrier);
        let recovered = Carrier::from_stage(&row, carrier.project_root.clone(), keep).unwrap();
        let mut client = Client::new(false);
        client.retention = Some(SessionRetention { max_days: Some(30) });
        carrier
            .send(&client, &db, &carrier.child, "turn-two", "prompt", "system")
            .await
            .unwrap();
        carrier
            .send(&client, &db, "check-child", "check", "prompt", "system")
            .await
            .unwrap();
        recovered
            .send(
                &client,
                &db,
                "stored-check-child",
                "stored-check",
                "prompt",
                "system",
            )
            .await
            .unwrap();
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends[0].1.retention_policy, None);
        for (_, request) in &sends[1..] {
            assert_eq!(
                serde_json::to_value(request).unwrap()["retention_policy"],
                policy,
                "keep {keep}"
            );
        }
    }
}

/// A store holding one committed publication with two candidate facts, as a
/// first turn leaves it for its second turn.
pub(super) fn store_with_candidates() -> (tempfile::TempDir, ContextDb, Job) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let mut job = job("pi");
    // Recovery claims stage keys process-wide, even for separate test databases.
    job.continuation.publication_id = format!(
        "turn-two-test-{}",
        dir.path().file_name().unwrap().to_string_lossy()
    );
    db.with_connection(|conn| -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES (?1, 'project', 'head', 1, ?2)",
            params![job.continuation.publication_id, crate::memory_writes::now_ms()],
        )?;
        conn.execute(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
                 VALUES ('project', ?1, 0, 'CONSTRAINTS', 'Releases need two reviewers.'),
                        ('project', ?1, 1, 'NAMING', 'Crates are named mc-*.')",
            [&job.continuation.publication_id],
        )?;
        Ok(())
    })
    .unwrap();
    (dir, db, job)
}

const MOVED_SCORING_TEXTS: [&str; 4] = [
    "Local-only scoring control.",
    "The other project's memory text.",
    "The workspace's memory text.",
    "The person's global memory text.",
];

/// One project's pending scoring item and three whose memories have since
/// acquired another owner. The foreign rows have distinct classification
/// timestamps so a score overwriting them cannot go unnoticed.
fn scoring_items_with_moved_memories(db: &ContextDb) {
    db.with_connection(|conn| {
        conn.execute("DELETE FROM memory_pending_facts", []).unwrap();
        for (index, text) in MOVED_SCORING_TEXTS.iter().enumerate() {
            let id = (index + 1) as i64;
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                  normalized_hash, importance, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1,'project','project','swe:constraints','CONSTRAINTS',?2,?2,25,1,1,1,1)",
                params![id, text],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO memory_classification_items(enqueue_sequence,project_path,memory_id,
                  saved_revision,source_session_id,tool_call_part_id,save_ordinal,excerpt)
                 VALUES (?1,'project',?1,1,'head',?2,1,'Excerpt at save time.')",
                params![id, format!("part-{id}")],
            )
            .unwrap();
        }
        conn.execute_batch(
            "UPDATE memories SET owner_id='other-project', revision=revision+1 WHERE id=2;
             UPDATE memories SET level='workspace', owner_id='shared-space', revision=revision+1 WHERE id=3;
             UPDATE memories SET level='global', owner_id='self', revision=revision+1 WHERE id=4;
             UPDATE memories SET classified_at=100+id WHERE id>1;",
        )
        .unwrap();
    });
}

#[tokio::test]
/// Live turn two scores a pending item only while its memory still belongs
/// to the project that queued it. A reply naming foreign items cannot change
/// those items or their memories.
async fn live_turn_two_scores_only_pending_items_whose_memories_still_belong_to_their_project() {
    let (_dir, db, job) = store_with_candidates();
    scoring_items_with_moved_memories(&db);
    let mut client = run::session_class_tests::Client::new(true);
    client.reply = Some(
        json!({"result":{"step":"turn_two","decisions":[],"scores":[
            {"item":1,"importance":71,"class":"durable"},
            {"item":2,"importance":72,"class":"durable"},
            {"item":3,"importance":73,"class":"durable"},
            {"item":4,"importance":74,"class":"durable"}
        ]}})
        .to_string(),
    );
    assert_eq!(run(&client, &db, &job).await, Outcome::Resolved);
    {
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        let prompt = sends[0].1.prompt.as_deref().unwrap();
        assert!(prompt.contains(MOVED_SCORING_TEXTS[0]));
        for text in &MOVED_SCORING_TEXTS[1..] {
            assert!(!prompt.contains(text), "foreign memory in prompt: {text}");
        }
    }
    db.with_connection(|conn| {
        let rows: Vec<_> = conn
            .prepare(
                "SELECT m.level,m.owner_id,m.revision,m.importance,m.classified_at IS NOT NULL,
                    i.state,i.importance,i.proposed_class,i.scored_at IS NOT NULL
             FROM memory_classification_items i JOIN memories m ON m.id=i.memory_id
             ORDER BY m.id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, bool>(8)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (
                    "project".into(),
                    "project".into(),
                    1,
                    71,
                    true,
                    "scored".into(),
                    Some(71),
                    Some("durable".into()),
                    true
                ),
                (
                    "project".into(),
                    "other-project".into(),
                    2,
                    25,
                    true,
                    "pending".into(),
                    None,
                    None,
                    false
                ),
                (
                    "workspace".into(),
                    "shared-space".into(),
                    2,
                    25,
                    true,
                    "pending".into(),
                    None,
                    None,
                    false
                ),
                (
                    "global".into(),
                    "self".into(),
                    2,
                    25,
                    true,
                    "pending".into(),
                    None,
                    None,
                    false
                ),
            ]
        );
        let foreign_classified_at: Vec<i64> = conn
            .prepare("SELECT classified_at FROM memories WHERE id > 1 ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(foreign_classified_at, [102, 103, 104]);
    });
}

#[test]
fn due_scoring_items_exclude_memories_the_item_project_no_longer_owns() {
    let (_dir, db, _job) = store_with_candidates();
    scoring_items_with_moved_memories(&db);
    db.with_connection(|conn| {
        assert_eq!(
            due_items(conn, "project", 4, &Reader::default()).unwrap(),
            [1]
        );
    });
}

#[test]
fn prompt_scoring_items_exclude_memories_the_item_project_no_longer_owns() {
    let (_dir, db, _job) = store_with_candidates();
    scoring_items_with_moved_memories(&db);
    db.with_connection(|conn| {
        let items = prompt_items(conn, &[1, 2, 3, 4], &Reader::default()).unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| (item.item, item.memory_id))
                .collect::<Vec<_>>(),
            [(1, 1)]
        );
    });
}

#[test]
fn in_flight_scores_leave_a_memory_that_changed_owner_and_its_item_untouched() {
    type Row = (
        i64,
        Option<i64>,
        i64,
        String,
        Option<i64>,
        Option<String>,
        Option<i64>,
    );
    let (_dir, db, _job) = store_with_candidates();
    scoring_items_with_moved_memories(&db);
    db.with_connection(|conn| {
        let foreign = |conn: &Connection| {
            conn.query_row(
                "SELECT m.importance,m.classified_at,m.revision,
                        i.state,i.importance,i.proposed_class,i.scored_at
                 FROM memories m JOIN memory_classification_items i ON i.memory_id=m.id
                 WHERE m.id=2",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .unwrap()
        };
        let before: Row = foreign(conn);
        let scores = [
            Score {
                item: 1,
                importance: 71,
                proposed_class: "durable".into(),
            },
            Score {
                item: 2,
                importance: 72,
                proposed_class: "durable".into(),
            },
        ];
        assert_eq!(record_scores(conn, &[1, 2], &scores).unwrap(), 1);
        assert_eq!(foreign(conn), before);
        assert_eq!(
            conn.query_row(
                "SELECT m.importance,i.state FROM memories m
                 JOIN memory_classification_items i ON i.memory_id=m.id WHERE m.id=1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .unwrap(),
            (71, "scored".into())
        );
    });
}

#[tokio::test]
async fn a_store_with_only_stranded_scoring_items_has_nothing_to_send() {
    let (_dir, db, job) = store_with_candidates();
    scoring_items_with_moved_memories(&db);
    db.with_connection(|conn| {
        conn.execute(
            "DELETE FROM memory_classification_items WHERE enqueue_sequence=1",
            [],
        )
        .unwrap();
    });
    let mut client = run::session_class_tests::Client::new(true);
    client.reply =
        Some(json!({"result":{"step":"turn_two","decisions":[],"scores":[]}}).to_string());
    assert_eq!(run(&client, &db, &job).await, Outcome::NothingToSend);
    assert!(client.sends.lock().unwrap().is_empty());
    db.with_connection(|conn| {
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM memory_stage_attempts", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
    });
}

#[tokio::test]
async fn a_replica_style_owner_change_leaves_its_stranded_item_unsent_and_unscored() {
    let (_dir, db, job) = store_with_candidates();
    db.with_connection(|conn| {
        conn.execute_batch(
            "DELETE FROM memory_pending_facts;
             INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                  importance,classified_at,first_seen_at,created_at,updated_at,last_seen_at)
             VALUES (1,'project','project','swe:constraints','CONSTRAINTS',
                     'A memory changed by a remote snapshot.','remote-hash',25,101,1,1,1,1);
             INSERT INTO memory_classification_items(enqueue_sequence,project_path,memory_id,
                  saved_revision,source_session_id,tool_call_part_id,save_ordinal,excerpt)
             VALUES (1,'project',1,1,'head','remote-part',1,'Remote-owner excerpt.');
             UPDATE memories SET level='workspace',owner_id='remote-workspace',revision=revision+1
              WHERE id=1;",
        )
        .unwrap();
    });
    let mut client = run::session_class_tests::Client::new(true);
    client.reply = Some(
        json!({"result":{"step":"turn_two","decisions":[],"scores":[
            {"item":1,"importance":90,"class":"durable"}
        ]}})
        .to_string(),
    );
    assert_eq!(run(&client, &db, &job).await, Outcome::NothingToSend);
    assert!(client.sends.lock().unwrap().is_empty());
    db.with_connection(|conn| {
        assert_eq!(
            conn.query_row(
                "SELECT m.importance,m.classified_at,m.revision,i.state
                 FROM memories m JOIN memory_classification_items i ON i.memory_id=m.id WHERE m.id=1",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .unwrap(),
            (25, Some(101), 2, "pending".into())
        );
    });
}

#[tokio::test]
async fn scoring_turn_without_a_moved_memory_matches_its_recorded_request_and_writes() {
    let (_dir, db, mut job) = store_with_candidates();
    job.continuation.publication_id = "unchanged-scoring-fixture".into();
    db.with_connection(|conn| {
        conn.execute_batch(
            "DELETE FROM memory_pending_facts;
             UPDATE memory_publications SET publication_id='unchanged-scoring-fixture';
             INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                  importance,first_seen_at,created_at,updated_at,last_seen_at)
             VALUES (1,'project','project','swe:constraints','CONSTRAINTS',
                     'An unchanged project memory.','unchanged-hash',25,1,1,1,1);
             INSERT INTO memory_classification_items(enqueue_sequence,project_path,memory_id,
                  saved_revision,source_session_id,tool_call_part_id,save_ordinal,excerpt)
             VALUES (1,'project',1,1,'head','unchanged-part',1,'Unchanged scoring excerpt.');",
        )
        .unwrap();
    });
    let mut client = run::session_class_tests::Client::new(true);
    client.reply = Some(
        json!({"result":{"step":"turn_two","decisions":[],"scores":[
            {"item":1,"importance":67,"class":"durable"}
        ]}})
        .to_string(),
    );
    assert_eq!(run(&client, &db, &job).await, Outcome::Resolved);
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(
        serde_json::to_string_pretty(&sends[0].1).unwrap() + "\n",
        include_str!("../../../testdata/turn-two-scoring-without-moved-memory.json")
    );
    drop(sends);
    db.with_connection(|conn| {
        type Written = (
            i64,
            String,
            String,
            i64,
            i64,
            bool,
            i64,
            String,
            String,
            Option<i64>,
            Option<String>,
            bool,
        );
        let written: Written = conn
            .query_row(
                "SELECT m.id,m.level,m.owner_id,m.revision,m.importance,m.classified_at IS NOT NULL,
                        i.enqueue_sequence,i.project_path,i.state,i.importance,i.proposed_class,
                        i.scored_at IS NOT NULL
                 FROM memories m JOIN memory_classification_items i ON i.memory_id=m.id
                 WHERE m.id=1",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            written,
            (
                1,
                "project".into(),
                "project".into(),
                1,
                67,
                true,
                1,
                "project".into(),
                "scored".into(),
                Some(67),
                Some("durable".into()),
                true,
            )
        );
    });
}

/// A manual release-build measurement of the scoring selection's fixed
/// fixture cost. It is ignored so timing never makes a test suite flaky.
#[test]
#[ignore]
fn scoring_selection_benchmark_5000_memories_500_pending_items() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for id in 1..=5_000_i64 {
            tx.execute(
                "INSERT INTO memories(id,level,owner_id,category,origin_category,content,
                      normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at)
                 VALUES (?1,'project','project','swe:constraints','CONSTRAINTS',?2,?2,25,1,1,1,1)",
                params![id, format!("memory {id}")],
            )
            .unwrap();
        }
        for id in 1..=500_i64 {
            tx.execute(
                "INSERT INTO memory_classification_items(project_path,memory_id,saved_revision,
                      source_session_id,tool_call_part_id,save_ordinal,excerpt)
                 VALUES ('project',?1,1,'head',?2,1,'scoring excerpt')",
                params![id, format!("part-{id}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        for _ in 0..20 {
            assert_eq!(due_items(conn, "project", 500, &Reader::default()).unwrap().len(), 500);
        }
        let started = std::time::Instant::now();
        for _ in 0..200 {
            std::hint::black_box(due_items(conn, "project", 500, &Reader::default()).unwrap());
        }
        let elapsed = started.elapsed();
        println!(
            "SCORING_SELECTION memories=5000 pending_items=500 iterations=200 total_ms={} mean_us={:.3}",
            elapsed.as_secs_f64() * 1_000.0,
            elapsed.as_secs_f64() * 1_000_000.0 / 200.0
        );
    });
}

#[tokio::test]
async fn review_1201_d1_snapshot_classifies_only_project_owned_memories() {
    let (_dir, db, job) = store_with_candidates();
    db.with_connection(|conn| conn.execute_batch(
        "DELETE FROM memory_pending_facts;
         INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at)
         VALUES (1,'project','project','swe:constraints','CONSTRAINTS','Project-local scoring.','a',1,1,1,1),
                (2,'project','other','swe:constraints','CONSTRAINTS','Foreign project scoring.','b',1,1,1,1),
                (3,'global','self','user:unsorted','USER_MEMORY','Personal scoring.','c',1,1,1,1),
                (4,'workspace','shared','swe:constraints','CONSTRAINTS','Shared workspace scoring.','d',1,1,1,1);
         INSERT INTO memory_embeddings SELECT id,zeroblob(16),'fixture' FROM memories;
         INSERT INTO memory_classification_items(project_path,memory_id,saved_revision,
              source_session_id,tool_call_part_id,save_ordinal,excerpt)
         SELECT 'project',id,1,'head','item-' || id,id,'An excerpt.' FROM memories;"
    )).unwrap();
    let (snapshot, _) = run::lab_store::snapshot(
        &db.path,
        "project",
        Some("shared"),
        run::lab_store::SNAPSHOT_MAX,
    )
    .unwrap();
    let prepared = prepare_lab(&snapshot, &job, None, &db.path)
        .await
        .unwrap()
        .unwrap();
    assert!(prepared.prompt.contains("Project-local scoring."));
    for outside in [
        "Foreign project scoring.",
        "Personal scoring.",
        "Shared workspace scoring.",
    ] {
        assert!(
            !prepared.prompt.contains(outside),
            "outside scoring item: {outside}"
        );
    }
    snapshot.with_connection(|conn| {
        for (table, column, expected) in [
            ("memories", "id", &[1, 4][..]),
            ("memory_embeddings", "memory_id", &[1, 4]),
            ("memory_classification_items", "memory_id", &[1]),
        ] {
            let ids = conn
                .prepare(&format!("SELECT {column} FROM {table} ORDER BY {column}"))
                .unwrap()
                .query_map([], |row| row.get::<_, i64>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(ids, expected, "{table}");
        }
    });
}

#[tokio::test]
async fn review_1201_d3_and_d4_neighbour_revision_comes_from_the_snapshot() {
    let (_dir, db, job) = store_with_candidates();
    db.with_connection(|conn| conn.execute_batch(
        "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at)
         VALUES (1,'project','project','swe:constraints','CONSTRAINTS','Releases require two reviewers. Never skip lint.','a',1,1,1,1);
         UPDATE memory_pending_facts SET anchor_known=1,content='Releases require three reviewers instead of two.' WHERE id=1;
         INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
         SELECT publication_id,'head',1,1,'U','[\"Releases now require three reviewers instead of two.\"]',
                'Releases now require three reviewers instead of two.' FROM memory_publications;
         INSERT INTO memory_fact_block_links(fact_id,block_id) VALUES (1,1);"
    )).unwrap();
    let (snapshot, _) =
        run::lab_store::snapshot(&db.path, "project", None, run::lab_store::SNAPSHOT_MAX).unwrap();
    db.with_connection(|conn| conn.execute_batch(
        "UPDATE memories SET content='Releases require two reviewers. Skip lint.' ,revision=2 WHERE id=1;
         INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at)
         VALUES (2,'project','project','swe:constraints','CONSTRAINTS','Releases require three reviewers; inserted after snapshot.','b',1,1,1,1);"
    )).unwrap();
    let stage = prepare_lab(&snapshot, &job, None, &db.path)
        .await
        .unwrap()
        .unwrap();
    assert!(stage.prompt.contains("- #1 rev 1 "), "{}", stage.prompt);
    assert!(stage.prompt.contains("Never skip lint."));
    assert!(!stage.prompt.contains("inserted after snapshot"));
    let reply = run::Reply {
        text: json!({"result":{"step":"turn_two","decisions":[{
            "fact_id":1,"action":"edit","target_id":1,"revision":1,
            "replaced":[{"memory_id":1,"clause":1,"block":1,"excerpt":"Releases now require three reviewers instead of two."}],
            "added":[{"text":"Releases require three reviewers. ","block":1,"excerpt":"Releases now require three reviewers instead of two."}],
            "kept":[{"memory_id":1,"clause":2}],"final_text":"Releases require three reviewers. Never skip lint.","check":"Updated at [1]."
        }],"scores":[]}}).to_string(),
        length_capped:false,steps:Some(1),
    };
    let verdict = lab_verdict(
        &run::session_class_tests::Client::new(true),
        &snapshot,
        &job,
        &stage,
        &reply,
    )
    .unwrap();
    assert_eq!(verdict["plannedFactChecks"], 4, "{verdict}");
}

#[tokio::test]
async fn summary_lab_snapshot_prepares_the_live_turn_two_prompt_byte_for_byte() {
    let (_dir, db, job) = store_with_candidates();
    db.with_connection(|conn| conn.execute_batch(
        "INSERT INTO memories(id,category,origin_category,content,normalized_hash, first_seen_at,created_at,updated_at,last_seen_at,level,owner_id)
         VALUES(1,'swe:constraints','CONSTRAINTS','Releases need two reviewers.','first',1,1,1,1,'project','project'),
               (2,'swe:constraints','CONSTRAINTS','Crates are named mc-two.','other',1,1,1,1,'project','another');
         INSERT INTO memory_classification_items(project_path,memory_id,saved_revision,source_session_id,tool_call_part_id,save_ordinal,excerpt)
         VALUES('project',1,1,'head','item',3,'These releases need two reviewers.');"
    )).unwrap();
    let (snapshot, _) =
        run::lab_store::snapshot(&db.path, &job.project, None, run::lab_store::SNAPSHOT_MAX)
            .unwrap();
    let prepared = prepare_lab(&snapshot, &job, None, &db.path)
        .await
        .unwrap()
        .unwrap();
    let client = run::session_class_tests::Client::new(true);
    let _ = send(&client, &db, &job).await.unwrap();
    let sent = client.sends.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        prepared.prompt.as_bytes(),
        sent[0].1.prompt.as_deref().unwrap().as_bytes()
    );
    assert!(prepared.prompt.contains("Releases need two reviewers."));
    assert!(prepared
        .prompt
        .contains("These releases need two reviewers."));
}

/// Each candidate fact's state, attempts and reserving stage.
type FactLedger = Vec<(String, i64, Option<String>)>;

/// Every candidate's state, attempts and reservation, and every second-turn
/// stage's state.
fn ledger(db: &ContextDb) -> (FactLedger, Vec<String>) {
    db.with_connection(|conn| {
        let facts = conn
            .prepare("SELECT state, fact_attempts, reserved_stage_key FROM memory_pending_facts ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let stages = conn
            .prepare("SELECT state FROM memory_stage_attempts WHERE stage = 'turn_two' ORDER BY run_attempt")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        (facts, stages)
    })
}

/// The request and reply the store's one second-turn stage holds, and its
/// state.
fn only_stage(db: &ContextDb) -> StageRow {
    db.with_connection(|conn| {
        let key: String = conn
            .query_row(
                "SELECT stage_key FROM memory_stage_attempts WHERE stage = 'turn_two'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        stage_row(conn, &key).unwrap().unwrap()
    })
}

/// A settled stage is only read for what it carried. Its prompt can be 160 KB,
/// and every later second turn of the project parses the row again to count
/// how often a memory was sent for scoring.
#[tokio::test(start_paused = true)]
async fn a_settled_stage_keeps_what_it_carried_but_not_its_prompt_and_reply() {
    use crate::summary::run::{
        account_wait_send_tests,
        never_ran_tests::{active, completed, Client},
    };
    let decisions = json!({"result": {"step": "turn_two", "decisions": [
        {"fact_id": 1, "action": "new", "check": "new fact"},
        {"fact_id": 2, "action": "new", "check": "new fact"}
    ]}})
    .to_string();
    let carried = json!({"1": 0, "2": 0});

    let (_dir, db, job) = store_with_candidates();
    let client = Client::new(vec![active()], vec![completed(decisions)]);
    assert_eq!(run(&client, &db, &job).await, Outcome::Resolved);
    let stage = only_stage(&db);
    assert_eq!(stage.state, "resolved");
    assert_eq!(stage.request.get("prompt"), None);
    assert_eq!(stage.request["factAttempts"], carried);
    assert_eq!(stage.request["items"], json!([]));
    let reply = stage.reply.unwrap();
    assert_eq!(reply.get("text"), None);
    assert_eq!(reply["lengthCapped"], false);

    let (_dir, db, job) = store_with_candidates();
    let refused = account_wait_send_tests::Client::new(account_wait_send_tests::Answer::RefuseSend);
    assert_eq!(run(&refused, &db, &job).await, Outcome::Requeued);
    let stage = only_stage(&db);
    assert_eq!(stage.state, "revoked");
    assert_eq!(stage.request.get("prompt"), None);
    assert_eq!(stage.request["factAttempts"], carried);
    assert_eq!(stage.request["itemsHeldForAccount"], json!([]));
}

/// The reply a stage failed on is what explains the failure.
#[tokio::test(start_paused = true)]
async fn a_failed_stage_keeps_its_prompt_and_reply_until_it_is_old() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};
    let (_dir, db, job) = store_with_candidates();
    let client = Client::new(vec![active()], vec![completed("no envelope")]);
    run(&client, &db, &job).await;
    let stage = only_stage(&db);
    assert_eq!(stage.state, "envelope_failed");
    assert!(stage.request["prompt"].is_string());
    assert_eq!(stage.reply.unwrap()["text"], "no envelope");

    // A send as old as the clean-up's limit was passed by it while it was
    // open, so it is cleared where it fails.
    let (_dir, db, job) = store_with_candidates();
    let mut lost = Client::new(vec![active()], vec![]);
    lost.lose_ack_at = Some(1);
    assert_eq!(run(&lost, &db, &job).await, Outcome::InFlight);
    let key = lost.sends.lock().unwrap()[0].1.send_id.clone();
    assert!(only_stage(&db).request["prompt"].is_string());
    db.with_connection(|conn| {
        conn.execute("UPDATE memory_stage_attempts SET started_at = 1", [])
            .unwrap()
    });
    assert!(charge_stage(&db, &key, "outcome_unknown", "expired").unwrap());
    let stage = only_stage(&db);
    assert_eq!(stage.state, "expired");
    assert_eq!(stage.request.get("prompt"), None);
    assert_eq!(stage.request["factAttempts"], json!({"1": 0, "2": 0}));
}

fn untouched() -> FactLedger {
    vec![("retryable".into(), 0, None), ("retryable".into(), 0, None)]
}

/// Two summaries of the store's publication: the first states fact 1, the
/// second fact 2, and fact 3 names no line of either.
fn summarize_candidates(db: &ContextDb, job: &Job) {
    db.with_connection(|conn| {
        conn.execute_batch(&format!(
            "INSERT INTO compartments (id, session_id, harness, sequence, start_message, end_message,
                                       title, content, created_at) VALUES
                 (11, 'head', 'pi', 1, 1, 10, 'a', 'kept', 1),
                 (12, 'head', 'pi', 2, 11, 20, 'b', 'reverted', 1);
             INSERT INTO memory_activity_ledger(project_path, publication_id, compartment_id, committed_at)
                 VALUES ('project', '{publication}', 11, 1), ('project', '{publication}', 12, 1);
             INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
                 VALUES ('project', '{publication}', 2, 'NAMING', 'Tests are named after rules.');
             UPDATE memory_pending_facts SET compartment_id = id + 10, anchor_known = 1 WHERE id < 3;
             INSERT INTO memory_fact_blocks(id, publication_id, source_session_id, start_ordinal,
                                            end_ordinal, role, parts_json, joined_text) VALUES
                 (1, '{publication}', 'head', 3, 3, 'U', '[]', ''),
                 (2, '{publication}', 'head', 13, 13, 'U', '[]', '');
             INSERT INTO memory_fact_block_links(fact_id, block_id) VALUES (1, 1), (2, 1), (2, 2);",
            publication = job.continuation.publication_id
        ))
    })
    .unwrap();
}

#[test]
fn a_reverted_summarys_facts_are_never_offered_to_a_second_turn() {
    let (_dir, db, job) = store_with_candidates();
    summarize_candidates(&db, &job);
    let offered = |job: &Job| -> Vec<i64> {
        turn_facts(&db, job)
            .unwrap()
            .iter()
            .map(|fact| fact.id)
            .collect()
    };
    assert_eq!(offered(&job), [1, 2, 3]);
    db.delete_compartments_from("pi", "head", 2).unwrap();
    assert_eq!(offered(&job), [1]);
    // Neither does a later session of the project take them as backlog.
    let mut later = job.clone();
    later.continuation.publication_id = "a-later-publication".into();
    assert_eq!(offered(&later), [1]);
    let blocks: Vec<i64> = db.with_connection(|conn| {
        conn.prepare("SELECT id FROM memory_fact_blocks")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    });
    assert_eq!(blocks, [1], "the evidence fact 1 still cites stays");
}

#[test]
fn a_revert_leaves_decided_facts_and_other_harnesses_alone() {
    let (_dir, db, job) = store_with_candidates();
    summarize_candidates(&db, &job);
    db.delete_compartments_from("opencode", "head", 1).unwrap();
    assert_eq!(turn_facts(&db, &job).unwrap().len(), 3);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_pending_facts SET state = 'applied' WHERE id = 2",
            [],
        )
    })
    .unwrap();
    db.delete_compartments_from("pi", "head", 2).unwrap();
    assert_eq!(
        ledger(&db).0,
        [("retryable".into(), 0, None), ("applied".into(), 0, None)]
    );
}

/// The person reverts while the model decides: the reply can't write what was
/// taken back, and the fact that stayed is offered again with none of its
/// attempts spent.
#[tokio::test(start_paused = true)]
async fn a_revert_during_a_second_turn_keeps_its_reply_from_writing_the_fact() {
    let (_dir, db, job) = store_with_candidates();
    summarize_candidates(&db, &job);
    let facts = turn_facts(&db, &job).unwrap();
    let reserved = prepare(&db, &job, &Carrier::of(&job), &facts, None, None)
        .await
        .unwrap()
        .unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET state = 'replied' WHERE stage_key = ?1",
            [&reserved.stage],
        )
    })
    .unwrap();
    db.delete_compartments_from("pi", "head", 2).unwrap();
    let late = applier::Reservation {
        stage_key: reserved.stage.clone(),
        fact_id: 2,
        project: "project".into(),
        attempts: 0,
    };
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        assert!(matches!(
            applier::resolve(
                &tx,
                "late",
                "project",
                2,
                Some(&late),
                "covered",
                applier::Resolution::Covered,
                "covered",
                None,
                None,
            ),
            Err(applier::Error::ReservationLost)
        ));
    });
    assert!(db
        .with_connection(|conn| consume_check_for_tests(conn, &reserved.stage))
        .unwrap());
    assert_eq!(
        ledger(&db),
        (vec![("retryable".into(), 0, None)], vec!["revoked".into()])
    );
}

#[path = "turn_two_stop_tests.rs"]
mod stop_tests;

#[tokio::test]
async fn each_paid_summary_request_has_one_distinct_usage_id() {
    use crate::summary::run::{
        account_wait_send_tests,
        never_ran_tests::{active, Client},
    };
    let (_dir, db, mut job) = store_with_candidates();
    let mut first = account_wait_send_tests::job();
    first.project = Some(job.project.clone());
    first.memory_enabled = true;
    first.emergency = true;
    let mut client = Client::new(vec![active()], vec![]);
    client.lose_ack_at = Some(1);
    client.reports_usage = true;
    let client = std::sync::Arc::new(client);
    let writer = crate::search::background::Background::new(
        client.clone(),
        db.path.clone(),
        db.message_index.clone(),
    );
    let record = crate::summary::telemetry::Record::start(
        writer.historian_writer(),
        first.session.clone(),
        None,
    );
    let mut summary = run::run_tracked(client.as_ref(), Some(&db), &first, Some(record))
        .await
        .unwrap()
        .unwrap();
    let stored = db
        .publish_summaries_with_receipt(
            &first.session.harness,
            &first.session.session,
            &summary.validated.compartments,
            summary.publication.as_ref(),
            &crate::context_db::Recall::default(),
            crate::context_db::Obsolete::default(),
            10,
        )
        .unwrap();
    let telemetry = summary.telemetry.take().unwrap();
    telemetry.published(&summary.validated, &stored.ids, stored.events, None);
    job.continuation = summary.continuation.unwrap();
    job.continuation.telemetry = Some(telemetry);
    let carrier = Carrier::of(&job);
    carrier
        .send(
            client.as_ref(),
            &db,
            &carrier.child,
            "stage",
            "prompt",
            "system",
        )
        .await
        .unwrap();
    carrier
        .send(
            client.as_ref(),
            &db,
            "check-child",
            "stable-check",
            "prompt",
            "system",
        )
        .await
        .unwrap();
    {
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 4);
        assert_eq!(sends[0].1.send_id, sends[1].1.send_id);
        let bodies = client.report_bodies.lock().unwrap();
        for body in bodies.iter() {
            eprintln!("{body}");
        }
        assert_eq!(bodies.len(), 3);
        for (body, suffix) in bodies.iter().zip(["turn1", "turn2", "check:stable-check"]) {
            assert_eq!(body["decision_id"], carrier.decision_id);
            assert_eq!(
                body["usage"]["run_id"],
                format!("{}:{suffix}", carrier.child)
            );
            assert_eq!(body["usage"]["input_tokens"], 100);
            assert_eq!(body["usage"]["cached_input_tokens"], 20);
            assert_eq!(body["usage"]["output_tokens"], 10);
        }
    }
    drop(carrier);
    drop(job);
    writer.historian_idle().await.unwrap().unwrap();
    db.with_connection(|conn| {
        let (winner, requests): (i64, i64) = conn.query_row(
            "SELECT subagent_invocation_id, json_extract(facts_by_category_json, '$.requests') FROM historian_runs WHERE status='success'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        let session = &first.session.session;
        let rows = crate::historian_telemetry_reader::get_subagent_invocations(conn, session).unwrap();
        assert_eq!(requests, 3);
        assert_eq!(rows.len(), 3, "the lost ack and same-ID re-send are one invocation");
        for task in ["turn_one", "turn_two", "fact_check"] {
            let row = rows.iter().find(|row| row.task.as_deref() == Some(task)).unwrap();
            assert_eq!(row.harness, first.session.harness);
            assert_eq!((row.input_tokens, row.cache_read_tokens, row.output_tokens), (100, 20, 10));
            assert_eq!(row.status, "completed");
            assert_eq!(row.parent_invocation_id, (task != "turn_one").then_some(winner));
            assert_eq!(row.id == winner, task == "turn_one");
        }
    });
}

#[tokio::test]
async fn turn_two_defers_whole_facts_when_the_child_window_is_full() {
    use crate::summary::{
        fit::{ContinuationWindow, Window},
        run::account_wait_send_tests::{Answer, Client},
    };
    let (_dir, db, mut job) = store_with_candidates();
    job.continuation.history = Some(ContinuationWindow {
        window: Window {
            counter: crate::count::Counter::for_model(None),
            context_window: 10_000,
        },
        system_tokens: 3_000,
        history_tokens: 6_000,
    });
    let client = Client::new(Answer::RefuseSend);
    let outcome = run(&client, &db, &job).await;
    assert_eq!(
        *client.sends.lock().unwrap(),
        0,
        "overfull continuation was sent: {outcome:?}"
    );
    assert!(matches!(outcome, Outcome::NothingToSend), "{outcome:?}");
    assert_eq!(ledger(&db), (untouched(), vec![]));
}

#[tokio::test(start_paused = true)]
async fn lost_turn_two_ack_keeps_the_original_reservations() {
    use crate::summary::run::never_ran_tests::{active, Client};
    let (_dir, db, job) = store_with_candidates();
    let mut client = Client::new(vec![active()], vec![]);
    client.lose_ack_at = Some(1);
    let outcome = run(&client, &db, &job).await;
    assert!(matches!(outcome, Outcome::InFlight), "{outcome:?}");
    let (facts, stages) = ledger(&db);
    let send = client.sends.lock().unwrap()[0].1.send_id.clone();
    assert_eq!(facts, vec![("in_flight".into(), 0, Some(send)); 2]);
    assert_eq!(stages, ["sending"]);
}

fn assert_recovery_applied_once(db: &ContextDb) {
    assert_eq!(
        ledger(db),
        (
            vec![("applied".into(), 0, None); 2],
            vec!["resolved".into()]
        )
    );
    db.with_connection(|conn| {
        let receipts: Vec<(i64, String)> = conn
            .prepare("SELECT fact_id, json_extract(receipt_json, '$.state') FROM memory_decision_receipts ORDER BY fact_id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(receipts, [(1, "applied".into()), (2, "applied".into())]);
    });
}

fn assert_same_send(
    first: &(Child, cortexkit_role_llm_runner::send::SendRequest),
    repeated: &(Child, cortexkit_role_llm_runner::send::SendRequest),
) {
    assert_eq!(first.0, repeated.0);
    assert_eq!(
        serde_json::to_vec(&first.1).unwrap(),
        serde_json::to_vec(&repeated.1).unwrap()
    );
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_recovered_turn_two_applies_the_paused_runs_reply_once() {
    use crate::summary::run::never_ran_tests::{
        active, completed, restart_reply, restart_result, Client,
    };
    let (_dir, db, job) = store_with_candidates();
    let mut before = Client::new(vec![active()], vec![]);
    before.lose_ack_at = Some(1);
    assert_eq!(run(&before, &db, &job).await, Outcome::InFlight);
    assert_eq!(ledger(&db).1, ["sending"]);

    let reply = json!({"result": {"step": "turn_two", "decisions": [
        {"fact_id": 1, "action": "new", "check": "new fact"},
        {"fact_id": 2, "action": "new", "check": "new fact"}
    ]}})
    .to_string();
    let after = Client::new(
        vec![restart_reply()],
        vec![restart_result(), completed(reply)],
    );
    assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
    assert_recovery_applied_once(&db);
    assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
    assert_recovery_applied_once(&db);
    let sends = after.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_same_send(&before.sends.lock().unwrap()[0], &sends[0]);
    assert_eq!(*after.reads.lock().unwrap(), ["run", "run"]);
}

#[tokio::test(start_paused = true)]
async fn fleet_join_recovers_an_unfinished_filing_stage_by_its_original_key() {
    use crate::summary::run::never_ran_tests::{
        active, completed, restart_reply, restart_result, Client,
    };
    let (_dir, db, mut job) = store_with_candidates();
    let mut before = Client::new(vec![active()], vec![]);
    before.lose_ack_at = Some(1);
    assert_eq!(run(&before, &db, &job).await, Outcome::InFlight);
    let stage = before.sends.lock().unwrap()[0].1.send_id.clone();
    assert_eq!(
        serde_json::from_str::<Value>(&stage).unwrap()[0],
        job.project
    );

    crate::legacy_projects::joins::apply_project_join_for_test(&db, &job.project, "pj-joined");
    job.project = "pj-joined".into();
    assert_eq!(
        ledger(&db).0,
        vec![("in_flight".into(), 0, Some(stage.clone())); 2]
    );
    db.with_connection(|conn| {
        let moved: String = conn
            .query_row(
                "SELECT project_path FROM memory_stage_attempts WHERE stage_key = ?1",
                [&stage],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(moved, job.project);
    });

    let reply = json!({"result": {"step": "turn_two", "decisions": [
        {"fact_id": 1, "action": "new", "check": "new fact"},
        {"fact_id": 2, "action": "new", "check": "new fact"}
    ]}})
    .to_string();
    let after = Client::new(
        vec![restart_reply()],
        vec![restart_result(), completed(reply)],
    );
    for _ in 0..2 {
        assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
        assert_recovery_applied_once(&db);
    }
    let sends = after.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_same_send(&before.sends.lock().unwrap()[0], &sends[0]);
    db.with_connection(|conn| {
        let owners: Vec<String> = conn
            .prepare("SELECT owner_id FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(owners, [job.project.as_str(), job.project.as_str()]);
    });
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_recovered_fact_check_applies_the_paused_runs_verdict_once() {
    use crate::summary::run::never_ran_tests::{
        active, completed, restart_reply, restart_result, Client,
    };
    use cortexkit_role_llm_runner::send::SendReply;
    let (_dir, db, job) = store_with_candidates();
    let evidence = "Releases do not need one reviewer any more.";
    let kept = "Release notes go in the changelog.";
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at)
              VALUES (42, 'project', 'project', 'swe:constraints', 'CONSTRAINTS', ?1, 'old', 1, 1, 1, 1)",
            [format!("Releases need one reviewer.\n{kept}")],
        ).unwrap();
        conn.execute(
            "INSERT INTO memory_fact_blocks(publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
             VALUES (?1, 'head', 1, 1, 'user', ?2, ?3)",
            params![job.continuation.publication_id, json!([evidence]).to_string(), evidence],
        ).unwrap();
        conn.execute_batch(
            "INSERT INTO memory_fact_block_links(fact_id, block_id) VALUES (1, 1);
             UPDATE memory_pending_facts SET anchor_known = 1 WHERE id = 1;",
        ).unwrap();
    });
    let reply = json!({"result": {"step": "turn_two", "decisions": [
        {"fact_id": 1, "action": "edit", "check": "remove an outdated rule", "target_id": 42,
         "revision": 1, "removed": [{"memory_id": 42, "clause": 1, "block": 1, "excerpt": evidence}],
         "kept": [{"memory_id": 42, "clause": 2}], "final_text": kept},
        {"fact_id": 2, "action": "new", "check": "new fact"}
    ]}}).to_string();
    let mut before = Client::new(vec![active()], vec![completed(reply)]);
    before.lose_ack_at = Some(2);
    assert_eq!(run(&before, &db, &job).await, Outcome::InFlight);
    assert_eq!(ledger(&db).1, ["replied"]);
    let open_check: (String, String, Option<String>) = db.with_connection(|conn| {
        conn.query_row(
            "SELECT check_key, state, reply_json FROM memory_check_attempts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    });
    assert_eq!(open_check.1, "in_flight");
    assert!(open_check.2.is_none());
    let request = || -> Value {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT request_json FROM memory_check_attempts WHERE check_key = ?1",
                [&open_check.0],
                |row| row.get::<_, String>(0),
            )
            .map(|request| serde_json::from_str(&request).unwrap())
            .unwrap()
        })
    };
    assert!(request()["prompt"].is_string());
    assert_eq!(before.sends.lock().unwrap()[1].1.send_id, open_check.0);

    let disproof = r#"{"verdicts":[{"id":"[42,1,1]","verdict":"yes"}]}"#;
    let kept_clause = r#"{"verdicts":[{"id":"[42,1,2]","verdict":"no"}]}"#;
    let after = Client::new(
        vec![
            restart_reply(),
            SendReply::new("active").with_run_id("kept-run"),
        ],
        vec![
            restart_result(),
            completed(disproof),
            completed(kept_clause),
        ],
    );
    assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
    let check: (String, Option<String>) = db.with_connection(|conn| {
        conn.query_row(
            "SELECT state, reply_json FROM memory_check_attempts WHERE check_key = ?1",
            [&open_check.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    });
    assert_eq!(check.0, "resolved");
    assert_eq!(
        serde_json::from_str::<Value>(&check.1.unwrap()).unwrap()["verdicts"],
        json!([{"id": "[42,1,1]", "verdict": "yes"}])
    );
    let answered = request();
    assert_eq!(answered["prompt"], Value::Null, "nothing asks it again");
    assert!(answered["kind"].is_string());
    assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
    assert_recovery_applied_once(&db);
    let revised: (String, i64) = db.with_connection(|conn| {
        conn.query_row(
            "SELECT content, revision FROM memories WHERE id = 42",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    });
    assert_eq!(revised, (kept.into(), 2));
    let sends = after.sends.lock().unwrap();
    assert_eq!(
        sends.len(),
        2,
        "only the reattached disproof and the next required check"
    );
    assert_same_send(&before.sends.lock().unwrap()[1], &sends[0]);
    assert_eq!(*after.reads.lock().unwrap(), ["run", "run", "kept-run"]);
}

/// A rewrite whose text another memory already has is refused alone: the
/// facts behind it in the same reply are saved in the same pass.
#[tokio::test(start_paused = true)]
async fn a_repeating_rewrite_leaves_the_facts_behind_it_to_be_saved() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};
    let (_dir, db, job) = store_with_candidates();
    let evidence = "Releases do not need one reviewer any more.";
    let kept = "Release notes go in the changelog.";
    db.with_connection(|conn| {
        for (id, content) in [
            (42, format!("Releases need one reviewer.\n{kept}")),
            (43, kept.to_owned()),
        ] {
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                     first_seen_at, created_at, updated_at, last_seen_at)
                  VALUES (?1, 'project', 'project', 'swe:constraints', 'CONSTRAINTS', ?2, ?3, 1, 1, 1, 1)",
                params![id, content, crate::memory_writes::normalized_hash(&content)],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO memory_fact_blocks(publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
             VALUES (?1, 'head', 1, 1, 'user', ?2, ?3)",
            params![job.continuation.publication_id, json!([evidence]).to_string(), evidence],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO memory_fact_block_links(fact_id, block_id) VALUES (1, 1);
             UPDATE memory_pending_facts SET anchor_known = 1 WHERE id = 1;",
        )
        .unwrap();
    });
    let reply = json!({"result": {"step": "turn_two", "decisions": [
        {"fact_id": 1, "action": "edit", "check": "remove an outdated rule", "target_id": 42,
         "revision": 1, "removed": [{"memory_id": 42, "clause": 1, "block": 1, "excerpt": evidence}],
         "kept": [{"memory_id": 42, "clause": 2}], "final_text": kept},
        {"fact_id": 2, "action": "new", "check": "new fact"}
    ]}})
    .to_string();
    let client = Client::new(
        vec![active()],
        vec![
            completed(reply),
            completed(r#"{"verdicts":[{"id":"[42,1,1]","verdict":"yes"}]}"#),
            completed(r#"{"verdicts":[{"id":"[42,1,2]","verdict":"no"}]}"#),
        ],
    );
    run(&client, &db, &job).await;
    assert_eq!(
        ledger(&db),
        (
            vec![
                ("decided_pending".into(), 0, None),
                ("applied".into(), 0, None)
            ],
            vec!["resolved".into()]
        )
    );
    db.with_connection(|conn| {
        let refused: (String, i64) = conn
            .query_row(
                "SELECT reason, matched_memory_id FROM memory_pending_facts WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(refused, (applier::TEXT_REPEATS.into(), 43));
        let saved: i64 = conn
            .query_row(
                "SELECT count(*) FROM memories WHERE content = 'Crates are named mc-*.'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved, 1);
    });
}

#[tokio::test(start_paused = true)]
async fn confirmed_turn_two_timeout_cancel_releases_the_reservations() {
    use crate::summary::run::never_ran_tests::{active, Client};
    use cortexkit_role_llm_runner::run::{states, RunResult};
    let (_dir, db, job) = store_with_candidates();
    let mut client = Client::new(vec![active()], vec![RunResult::new("run", states::ACTIVE)]);
    client.confirms_cancel = true;
    let outcome = run(&client, &db, &job).await;
    assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    let (facts, stages) = ledger(&db);
    assert_eq!(facts, vec![("retryable".into(), 1, None); 2]);
    assert_eq!(stages, ["transport_failed"]);
    assert_eq!(client.sends.lock().unwrap().len(), 1);
}

/// The second turn's send meets the account wait, at the send or as the
/// error its run ends with: its stage is revoked, so both facts are
/// retryable again with no attempt spent, without parking the next summary.
#[tokio::test]
async fn account_wait_turn_two_revokes_its_stage_without_spending_attempts() {
    use crate::summary::run::account_wait_send_tests::{Answer, Client};
    let reset = crate::summary::account_wait::now_ms() + 60 * 60_000;
    for answer in [
        Answer::RefuseSend,
        Answer::RunEndsRefused,
        Answer::PausedForSpendLimit(reset),
    ] {
        let (_dir, db, job) = store_with_candidates();
        let client = Client::new(answer);
        let outcome = run(&client, &db, &job).await;
        assert_eq!(outcome, Outcome::Requeued);
        assert_eq!(ledger(&db), (untouched(), vec!["revoked".to_owned()]));
        assert_eq!(*client.sends.lock().unwrap(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn chatgpt_resolved_limits_size_both_summary_turns() {
    use crate::summary::run::account_wait_send_tests::{self, Answer, Client};
    use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer};

    let (_dir, db, mut job) = store_with_candidates();
    let mut client = Client::new(Answer::RunEndsFinal);
    client.scripted_answers = vec![Answer::Completed];
    let mut first = account_wait_send_tests::job();
    first.project = Some(job.project.clone());
    first.memory_enabled = true;
    first.emergency = true;
    let route = RouteRef::new("openai", "gpt-6.2-sol");
    let runner = RunnerRef::new(&first.session.runner, route.clone());
    // The top-level numbers represent the catalog's API-key limits. The
    // captured ChatGPT admission supplies the limits used for this selection.
    client.selected_answer = Some(
        SelectAnswer::new(
            "chatgpt",
            route,
            runner,
            1_050_000,
            128_000,
            u64::MAX,
            "test",
        )
        .with_limits(crate::routing::route_limits_samples::chatgpt_limits()),
    );

    let summary = run::run(&client, Some(&db), &first).await.unwrap().unwrap();
    job.continuation = summary.continuation.unwrap();
    let history = job.continuation.history.unwrap();
    assert_eq!(history.window.context_window, 500_000);
    assert_eq!(job.continuation.output_tokens, 32_000);
    run(&client, &db, &job).await;

    assert_eq!(client.requests.lock().unwrap().len(), 1);
    let sent = client.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].0, sent[1].0, "turn two uses the same child");
    for (_, request) in sent.iter() {
        assert_eq!(
            request.runner_params["generation"]["max_output_tokens"],
            32_000
        );
    }
}

#[tokio::test(start_paused = true)]
async fn account_reroute_a_refused_turn_two_requeues_for_the_next_summary_child() {
    use crate::summary::run::account_wait_send_tests::{self, Answer, Client};
    let (_dir, db, mut job) = store_with_candidates();
    let mut client = Client::new(Answer::RunEndsFinal);
    client.scripted_answers = vec![Answer::LongAccountLimit, Answer::Completed];
    let start = tokio::time::Instant::now();
    let outcome = run(&client, &db, &job).await;
    assert_eq!(ledger(&db), (untouched(), vec!["revoked".to_owned()]));
    assert!(!matches!(outcome, Outcome::AccountWait(_)), "{outcome:?}");
    assert!(
        client.requests.lock().unwrap().is_empty(),
        "no second-turn probe"
    );

    let mut first = account_wait_send_tests::job();
    first.project = Some(job.project.clone());
    first.memory_enabled = true;
    first.emergency = true;
    let summary = run::run(&client, Some(&db), &first).await.unwrap().unwrap();
    job.continuation = summary.continuation.unwrap();
    run(&client, &db, &job).await;
    let sent = client.sent.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_ne!(sent[0].0, sent[1].0, "the next summary has its own child");
    assert_eq!(sent[1].0, sent[2].0, "turn two runs in that child");
    assert!(sent[2]
        .1
        .prompt
        .as_deref()
        .unwrap()
        .contains("Releases need two reviewers."));
    assert_eq!(client.requests.lock().unwrap().len(), 1);
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn never_ran_turn_two_and_recovery_return_facts_without_spending_attempts() {
    use crate::summary::run::never_ran_tests::{active, handover, not_delivered, Client};
    let (_other_dir, other_db, other_job) = store_with_candidates();
    let other_client = Client::new(vec![active()], vec![handover("host_unreachable")]);
    let outcome = run(&other_client, &other_db, &other_job).await;
    assert!(matches!(outcome, Outcome::AccountWait(_)), "{outcome:?}");
    let other_stage = other_client.sends.lock().unwrap()[0].1.send_id.clone();
    // Another store's stage of the same key stays claimed throughout, as a
    // parallel test's would; it must not affect the stores below.
    let _working =
        Working::claim(&other_db, &other_stage).expect("claim the other fixture's stage");

    let mut clients: Vec<_> = not_delivered()
        .into_iter()
        .map(|reply| Client::new(vec![reply], vec![]))
        .collect();
    clients.push(Client::new(
        vec![active()],
        vec![handover("host_unreachable"); 2],
    ));
    for client in clients {
        let (_dir, db, job) = store_with_candidates();
        let outcome = run(&client, &db, &job).await;
        assert!(
            matches!(outcome, Outcome::AccountWait(_)),
            "fresh send: {outcome:?}"
        );
        assert_eq!(ledger(&db), (untouched(), vec!["revoked".to_owned()]));
        db.with_connection(|conn| {
            conn.execute_batch(
                "UPDATE memory_stage_attempts SET state = 'sending';
             UPDATE memory_pending_facts SET state = 'in_flight',
                 reserved_stage_key = (SELECT stage_key FROM memory_stage_attempts);",
            )
        })
        .unwrap();
        let outcome = run(&client, &db, &job).await;
        assert!(
            matches!(outcome, Outcome::AccountWait(_)),
            "recovery: {outcome:?}"
        );
        assert_eq!(ledger(&db), (untouched(), vec!["revoked".to_owned()]));
        let request: String = db.with_connection(|conn| {
            conn.query_row(
                "SELECT request_json FROM memory_stage_attempts",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert!(!request.contains("recoveryVisits"), "{request}");
    }
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_turn_two_requeues_facts_for_a_new_summary_child() {
    use crate::summary::run::{
        catalog_withdrawn_tests::refusal,
        never_ran_tests::{active, Client},
    };
    let (_dir, db, mut job) = store_with_candidates();
    let mut client = Client::new(vec![active()], vec![]);
    client.refuse_first = Some(refusal(0));
    let outcome = run(&client, &db, &job).await;
    assert!(matches!(outcome, Outcome::AccountWait(wait) if wait.code == "catalog_withdrawn"));
    assert_eq!(ledger(&db), (untouched(), vec!["revoked".to_owned()]));
    assert!(client.selections.lock().unwrap().is_empty());

    let mut first = run::account_wait_send_tests::job();
    first.project = Some(job.project.clone());
    first.memory_enabled = true;
    first.emergency = true;
    let summary = run::run(&client, Some(&db), &first).await.unwrap().unwrap();
    job.continuation = summary.continuation.unwrap();
    run(&client, &db, &job).await;
    let sent = client.sends.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_ne!(sent[0].0.session, sent[1].0.session);
    assert_eq!(sent[1].0.session, sent[2].0.session);
    assert!(sent[2]
        .1
        .prompt
        .as_deref()
        .unwrap()
        .contains("Releases need two reviewers."));
    assert_eq!(client.selections.lock().unwrap().len(), 1);
}

/// The hold of a stage that is not in the store, for a check run by itself.
fn a_reservation() -> Reservation {
    Reservation {
        stage_key: "stage".into(),
        fact_id: 1,
        project: "project".into(),
        attempts: 0,
    }
}

#[tokio::test(start_paused = true)]
async fn never_ran_fact_check_forgets_its_unrun_ledger_entry() {
    use crate::summary::run::never_ran_tests::{active, handover, not_delivered, Client};
    let mut clients: Vec<_> = not_delivered()
        .into_iter()
        .map(|reply| Client::new(vec![reply], vec![]))
        .collect();
    clients.push(Client::new(
        vec![active()],
        vec![handover("nothing_written")],
    ));
    for client in clients {
        let (_dir, db, job) = store_with_candidates();
        let resolver = Resolver {
            client: &client,
            db: &db,
            carrier: Carrier::of(&job),
            memory_enabled: true,
            auto_promote: true,
            authority: None,
            expected_pack: Expected::default(),
            line: None,
        };
        let check = Check {
            kind: gates::CheckKind::Disproof,
            operands: vec![gates::Operand {
                id: "memory:1@1:1".into(),
                text: "Ask before pushing.".into(),
            }],
            pairs: Vec::new(),
            input: "Releases need two reviewers.".into(),
        };
        assert!(matches!(
            resolver
                .check("decision", &check, &a_reservation())
                .await
                .unwrap(),
            Err(Stopped::AccountWait(_))
        ));
        let checks: i64 = db.with_connection(|conn| {
            conn.query_row("SELECT COUNT(*) FROM memory_check_attempts", [], |row| {
                row.get(0)
            })
            .unwrap()
        });
        assert_eq!(checks, 0);
    }
}

/// A send left open by an interrupted second turn is sent again on the next
/// one. When that meets the account wait, the open stage is revoked without
/// counting a recovery visit, and nothing else is sent to the same accounts.
#[tokio::test]
async fn account_wait_recovered_turn_two_is_revoked_without_a_visit() {
    use crate::summary::run::account_wait_send_tests::{Answer, Client};
    let (_dir, db, job) = store_with_candidates();
    run(&Client::new(Answer::RefuseSend), &db, &job).await;
    // Put the stage back as a send interrupted before its reply.
    db.with_connection(|conn| {
        conn.execute_batch(
            "UPDATE memory_stage_attempts SET state = 'sending';
             UPDATE memory_pending_facts SET state = 'in_flight',
                 reserved_stage_key = (SELECT stage_key FROM memory_stage_attempts);",
        )
    })
    .unwrap();
    let client = Client::new(Answer::RunEndsRefused);
    let outcome = run(&client, &db, &job).await;
    assert_eq!(outcome, Outcome::Requeued);
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(ledger(&db), (untouched(), vec!["revoked".to_owned()]));
    let request: String = db.with_connection(|conn| {
        conn.query_row(
            "SELECT request_json FROM memory_stage_attempts",
            [],
            |row| row.get(0),
        )
        .unwrap()
    });
    assert!(!request.contains("recoveryVisits"), "{request}");
}

/// A memory fact check that meets the account wait stops the stage instead
/// of counting as a failed check against the memory revision it guards, and
/// leaves no ledger row that says it was sent.
#[tokio::test]
async fn account_wait_fact_check_stops_the_stage_and_forgets_the_check() {
    use crate::summary::run::account_wait_send_tests::{Answer, Client};
    for answer in [Answer::RefuseSend, Answer::RunEndsRefused] {
        let (_dir, db, job) = store_with_candidates();
        let client = Client::new(answer);
        let resolver = Resolver {
            client: &client,
            db: &db,
            carrier: Carrier::of(&job),
            memory_enabled: true,
            auto_promote: true,
            authority: None,
            expected_pack: Expected::default(),
            line: None,
        };
        let check = Check {
            kind: gates::CheckKind::Disproof,
            operands: vec![gates::Operand {
                id: "memory:1@1:1".into(),
                text: "Ask before pushing.".into(),
            }],
            pairs: Vec::new(),
            input: "Releases need two reviewers.".into(),
        };
        match resolver
            .check("decision", &check, &a_reservation())
            .await
            .unwrap()
        {
            Err(Stopped::AccountWait(wait)) => assert_eq!(wait.send, SendKind::FactCheck),
            Err(Stopped::Unknown { .. }) => panic!("an unknown outcome"),
            Err(Stopped::Session) => panic!("this check was not stopped"),
            Ok(verdict) => panic!("judged as {verdict:?}"),
        }
        let checks: i64 = db.with_connection(|conn| {
            conn.query_row("SELECT COUNT(*) FROM memory_check_attempts", [], |row| {
                row.get(0)
            })
            .unwrap()
        });
        assert_eq!(checks, 0);
    }
}

/// A final account-selection refusal is no wait: the second turn fails to
/// send as before, and the attempt is spent.
#[tokio::test]
async fn account_wait_final_refusal_spends_the_turn_two_attempt_as_before() {
    use crate::summary::run::account_wait_send_tests::{Answer, Client};
    for answer in [Answer::RefuseSendFinal, Answer::RunEndsFinal] {
        let (_dir, db, job) = store_with_candidates();
        let outcome = run(&Client::new(answer), &db, &job).await;
        assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
        let (facts, stages) = ledger(&db);
        assert!(
            facts.iter().all(|(_, attempts, _)| *attempts == 1),
            "{facts:?}"
        );
        assert_eq!(stages, vec!["transport_failed".to_owned()]);
    }
}

/// The plugin hosts count an item's sends from the same table with their
/// own query (`ITEM_SENDS` in `turn-two-scoring.ts`). A stage revoked for an
/// account wait must count for neither side, or an item one side still
/// offers is retired by the other.
#[tokio::test]
async fn a_check_wait_does_not_refund_a_replied_scoring_prompt() {
    let (_dir, db, job) = store_with_candidates();
    run(
        &crate::summary::run::account_wait_send_tests::Client::new(
            crate::summary::run::account_wait_send_tests::Answer::RefuseSend,
        ),
        &db,
        &job,
    )
    .await;
    let stage: String = db.with_connection(|conn| {
        conn.execute_batch(
            "UPDATE memory_stage_attempts SET state = 'replied', request_json = json_set(request_json, '$.items', json('[42]'));
             UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = (SELECT stage_key FROM memory_stage_attempts);"
        ).unwrap();
        conn.query_row("SELECT stage_key FROM memory_stage_attempts", [], |row| row.get(0)).unwrap()
    });
    revoke_for_account(&db, &stage).unwrap();
    let row = db
        .with_connection(|conn| stage_row(conn, &stage))
        .unwrap()
        .unwrap();
    assert_eq!(sent_items(&row.request), [42]);
    assert_eq!(ledger(&db), (untouched(), vec!["revoked".into()]));
}

#[tokio::test]
async fn account_wait_revoked_stage_counts_no_item_send_on_either_side() {
    use crate::summary::run::account_wait_send_tests::{Answer, Client};
    const PLUGIN: &str = include_str!(
        "../../../../../packages/plugin/src/features/magic-context/memory/turn-two-scoring.ts"
    );
    let start = PLUGIN
        .find("const ITEM_SENDS = `")
        .expect("the plugin's ITEM_SENDS")
        + 20;
    let plugin_sends = &PLUGIN[start..start + PLUGIN[start..].find('`').unwrap()];
    let (_dir, db, job) = store_with_candidates();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                  first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (1, 'project', 'project', 'swe:constraints', 'CONSTRAINTS', 'Releases need two reviewers.', 'hash', 0, 0, 0, 0);
             INSERT INTO memory_classification_items(project_path, memory_id, saved_revision,
                     source_session_id, tool_call_part_id, save_ordinal, excerpt)
                 VALUES ('project', 1, 1, 'head', 'call', 1, 'The person said releases need two reviewers.');",
        )
    })
    .unwrap();
    let outcome = run(&Client::new(Answer::RefuseSend), &db, &job).await;
    assert_eq!(outcome, Outcome::Requeued);
    db.with_connection(|conn| {
        let held: String = conn
            .query_row(
                "SELECT request_json FROM memory_stage_attempts",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(held.contains("\"itemsHeldForAccount\":["), "{held}");
        for sends in [ITEM_SENDS, plugin_sends] {
            let counted: i64 = conn
                .query_row(
                    &format!("SELECT {sends} FROM memory_classification_items i"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(counted, 0, "{sends}");
        }
    });
}

/// An account limit pause revokes the stage without waiting for the deadline.
#[tokio::test(start_paused = true)]
async fn account_wait_turn_two_paused_for_an_account_revokes_its_stage() {
    use crate::summary::run::account_wait_send_tests::{Answer, Client};
    let (_dir, db, job) = store_with_candidates();
    let start = tokio::time::Instant::now();
    let outcome = run(&Client::new(Answer::PausedForAccount), &db, &job).await;
    assert_eq!(outcome, Outcome::Requeued);
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);
    assert_eq!(ledger(&db), (untouched(), vec!["revoked".to_owned()]));
}

/// The second turn's provisional scores are captured for the user's other
/// computers: one outbox row for each memory a score landed on
/// ([`crate::replica`]).
#[test]
fn provisional_scores_queue_one_outbox_row_per_scored_memory() {
    use crate::replica::test_support::{assert_changes_captured, mark_sent, state};
    let (_dir, db, _job) = store_with_candidates();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at)
             VALUES ('project', 'project', 'swe:naming', 'NAMING', 'Crates are named mc-*.', 'h1', 1, 1, 1, 1),
                    ('project', 'project', 'swe:naming', 'NAMING', 'Tests sit next to code.', 'h2', 1, 1, 1, 1);
             INSERT INTO memory_classification_items
                 (project_path, memory_id, saved_revision, source_session_id, tool_call_part_id, save_ordinal)
             VALUES ('project', 1, 1, 'head', 'part-1', 1), ('project', 2, 1, 'head', 'part-2', 2);",
        )
        .unwrap();
        mark_sent(conn);
        let before = state(conn);
        let scores = [Score {
            item: 1,
            importance: 70,
            proposed_class: "durable".into(),
        }];
        assert_eq!(record_scores(conn, &[1, 2], &scores).unwrap(), 1);
        assert_eq!(assert_changes_captured(conn, &before), ["memory:1"]);
    });
}

mod spending_placement {
    use super::*;
    use crate::summary::account_wait::{SendKind, TEST_NOW_MS};
    use crate::summary::placement;
    use crate::summary::placement_tests::{run_result, thalamus_run_status, PlacementRunner};

    #[tokio::test(start_paused = true)]
    async fn second_turn_replays_stop_with_no_second_model_no_attempt_and_hold() {
        let now = 1_800_000_000_000_i64;
        TEST_NOW_MS.scope(now, async {
            let makers: Vec<(&str, PlacementRunner)> = vec![
                ("direct", PlacementRunner::direct()),
                ("queued", PlacementRunner::queued("placement")),
                ("resumed result", PlacementRunner::ended(run_result("resumed"))),
                ("placement result", PlacementRunner::ended(run_result("placement"))),
                ("thalamus first-question", PlacementRunner::thalamus_delivery("first-question")),
                ("thalamus after-a-pause", PlacementRunner::thalamus_delivery("after-a-pause")),
            ];
            for (name, client) in makers {
                let (_dir, db, job) = store_with_candidates();
                let outcome = run(&client, &db, &job).await;
                let Outcome::AccountWait(wait) = &outcome else {
                    panic!("{name}: expected AccountWait outcome, got {outcome:?}");
                };
                assert!(wait.is_placement_changed(), "{name}: {wait:?}");
                assert_eq!(wait.send, SendKind::TurnTwo, "{name}");
                assert_eq!(wait.until_ms - wait.at_ms, placement::HOLD_MS, "{name}");
                assert_eq!(wait.until_ms, now + placement::HOLD_MS, "{name}");

                let stage = only_stage(&db);
                assert_eq!(stage.state, "revoked", "{name}: not left open for old-id recovery");
                assert_eq!(
                    stage.request["factAttempts"],
                    json!({"1": 0, "2": 0}),
                    "{name}: no fact attempt spent"
                );
                let free_facts: i64 = db
                    .with_connection(|conn| {
                        conn.query_row(
                            "SELECT COUNT(*) FROM memory_pending_facts WHERE state = 'retryable' AND reserved_stage_key IS NULL",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap()
                    });
                assert_eq!(free_facts, 2, "{name}: facts back for a later turn");
                assert_eq!(client.select_count(), 0, "{name}: turn two asks no second model");

                {
                    let sends = client.sends.lock().unwrap();
                    if name == "queued" {
                        assert!(sends.len() >= 2);
                        assert!(sends.iter().all(|(_, s)| s.send_id == sends[0].1.send_id));
                    } else {
                        assert_eq!(sends.len(), 1, "{name}: one turn-two request");
                    }
                    for (child, _) in sends.iter() {
                        assert_eq!(child.session, job.continuation.child.session, "{name}: same first-turn child");
                    }
                }
                assert!(client.reports.lock().unwrap().iter().all(|r| {
                    r.outcome != cortexkit_role_routing::report::Outcome::Failed
                }));

            }
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_fact_check_refused_for_its_placement_also_stops_and_holds() {
        let now = 1_800_000_000_000_i64;
        TEST_NOW_MS
            .scope(now, async {
                let (_dir, db, job) = store_with_candidates();
                let client = PlacementRunner::ended(run_result("resumed"));
                let resolver = Resolver {
                    client: &client,
                    db: &db,
                    carrier: Carrier::of(&job),
                    memory_enabled: true,
                    auto_promote: true,
                    authority: None,
                    expected_pack: Expected::default(),
                    line: None,
                };
                let check = Check {
                    kind: gates::CheckKind::Disproof,
                    operands: vec![gates::Operand {
                        id: "memory:1@1:1".into(),
                        text: "Ask before pushing.".into(),
                    }],
                    pairs: Vec::new(),
                    input: "Releases need two reviewers.".into(),
                };
                let outcome = resolver
                    .check("decision", &check, &a_reservation())
                    .await
                    .unwrap();
                let Err(Stopped::AccountWait(wait)) = outcome else {
                    panic!("a refused check must return a wait, not a verdict");
                };
                assert!(wait.is_placement_changed(), "{wait:?}");
                assert_eq!(wait.send, SendKind::FactCheck, "{wait:?}");
                assert_eq!(wait.until_ms, now + placement::HOLD_MS);
                assert_eq!(client.sends.lock().unwrap().len(), 1);
                let checks: i64 = db
                    .with_connection(|conn| {
                        conn.query_row("SELECT COUNT(*) FROM memory_check_attempts", [], |row| {
                            row.get(0)
                        })
                    })
                    .unwrap();
                assert_eq!(checks, 0, "no attempt is charged against the fact check");
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn turn_two_run_status_reader_reaches_the_same_hold() {
        let now = 1_800_000_000_000_i64;
        TEST_NOW_MS
            .scope(now, async {
                for status in [
                    crate::summary::placement_tests::run_status("resumed"),
                    thalamus_run_status("after-a-pause"),
                ] {
                    let (_dir, db, job) = store_with_candidates();
                    let client = PlacementRunner::status_only(status);
                    let outcome = run(&client, &db, &job).await;
                    let Outcome::AccountWait(wait) = &outcome else {
                        panic!("expected AccountWait from run.status, got {outcome:?}");
                    };
                    assert!(wait.is_placement_changed());
                    assert_eq!(client.sends.lock().unwrap().len(), 1);
                }
            })
            .await;
    }
}
