use super::test_support::*;
use super::*;

#[test]
fn turn_two_cannot_reserve_a_summary_only_job_or_its_publication() {
    use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;

    let (_dir, db, mut job) = store_with_candidates();
    let selected = turn_facts(&db, &job).unwrap();
    assert!(!selected.is_empty());
    let prompts = selected
        .iter()
        .map(|fact| {
            (
                fact.id,
                PromptFact {
                    fact_id: fact.id,
                    category: fact.category.clone(),
                    content: fact.content.clone(),
                    source_session_id: job.owner.session.clone(),
                    anchor_known: fact.anchor_known,
                    backlog: false,
                    blocks: Vec::new(),
                    neighbours: Vec::new(),
                },
            )
        })
        .collect();
    let reserve_job = |job: &Job| {
        db.with_connection(|conn| {
            reserve(
                conn,
                job,
                &Carrier::of(job),
                &selected,
                &prompts,
                false,
                None,
                &Reader::default(),
                (None, visibility::generation()),
            )
        })
        .unwrap()
    };
    let project = std::mem::replace(&mut job.project, SUMMARY_ONLY_STAGE_KEY.into());
    assert!(job.actual_project().is_none());
    assert!(reserve_job(&job).is_none());
    job.project = project;

    let publication_project = |scope| {
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memory_publications SET project_path = ?1 WHERE publication_id = ?2",
                params![scope, job.continuation.publication_id],
            )
        })
        .unwrap();
    };
    publication_project(SUMMARY_ONLY_STAGE_KEY);
    assert!(reserve_job(&job).is_none());
    publication_project(&job.project);
    assert!(
        reserve_job(&job).is_some(),
        "the candidates can be reserved by their real project"
    );
}

#[test]
fn summary_only_does_not_authorize_reading_or_revising_a_project_neighbour() {
    use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;
    use crate::summary::two_pass::gates::{in_scope, Source};

    let (_dir, db, _) = store_with_candidates();
    for (id, project, visible) in [(1, "project", true), (2, SUMMARY_ONLY_STAGE_KEY, false)] {
        let source = Source {
            id,
            revision: 1,
            level: "project".into(),
            owner: project.into(),
            status: "active".into(),
            content: "Keep the branch alias.".into(),
        };
        db.with_connection(|conn| conn.execute(
            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                first_seen_at,created_at,updated_at,last_seen_at)
             VALUES (?1,'project',?2,'swe:naming','NAMING',?3,?4,1,1,1,1)",
            params![id, project, source.content, format!("hash-{id}")],
        )).unwrap();
        let neighbour = db
            .with_connection(|conn| neighbour_of(conn, project, None, None, id, &Reader::default()))
            .unwrap();
        assert_eq!(neighbour.is_some(), visible);
        assert_eq!(in_scope(&source, project, None, None), visible);
    }
}

#[ignore = "restart timing probe"]
#[tokio::test]
async fn restart_release_cost() {
    for (closed, chats) in [
        (2000, 0),
        (2000, 1),
        (2000, 8),
        (8000, 0),
        (8000, 1),
        (8000, 8),
    ] {
        let (_dir, db, job) = store_with_candidates();
        let facts = turn_facts(&db, &job).unwrap();
        let sample = prepare(&db, &job, &Carrier::of(&job), &facts, None, None)
            .await
            .unwrap()
            .unwrap();
        db.with_connection(|conn| {
            let mut request = stage_row(conn, &sample.stage).unwrap().unwrap().request;
            request.as_object_mut().unwrap().remove("prompt");
            request["visibilityProcess"] = json!("prior process");
            let tx = conn.transaction().unwrap();
            tx.execute_batch("DELETE FROM memory_pending_facts; DELETE FROM memory_stage_attempts;").unwrap();
            let mut bytes = 0;
            for n in 1..=closed+chats {
                let key = format!("stage-{n:06}");
                let publication = format!("pub-{n:06}");
                tx.prepare_cached("INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at)
                    VALUES(?1,'project',?2,?3,1)").unwrap()
                    .execute(params![publication, format!("chat-{}", n%40), n+1]).unwrap();
                let mut ids = serde_json::Map::new();
                for id in n*5_i64..n*5+5 {
                    ids.insert(id.to_string(), json!(0));
                    if n > closed {
                        tx.execute(
                            "INSERT INTO memory_pending_facts(id, project_path, publication_id, fact_index, category, content, state, reserved_stage_key)
                             VALUES (?1, 'project', ?2, ?3, 'CONSTRAINTS', 'test fact', 'in_flight', ?4)",
                            params![id, publication, id%5, key],
                        ).unwrap();
                    }
                }
                request["factAttempts"] = Value::Object(ids);
                let body = request.to_string();
                if n <= closed { bytes += body.len(); }
                tx.prepare_cached("INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage, session_id, harness, carrier, state, request_json, started_at)
                     VALUES(?1, 'project', ?2, 1, 'turn_two', ?3, 'pi', 'ck-mc:runner', ?4, ?5, 1)").unwrap()
                    .execute(params![key, publication, format!("chat-{}", n%40), if n <= closed {"resolved"} else {"sending"}, body]).unwrap();
            }
            tx.commit().unwrap();
            let start = std::time::Instant::now();
            release_at_restart(conn).unwrap();
            let elapsed = start.elapsed();
            let count:i64 = conn.query_row("SELECT count(*) FROM memory_pending_facts WHERE state='retryable'",[], |r|r.get(0)).unwrap();
            assert_eq!(count, chats * 5);
            eprintln!("{closed} resolved stages ({bytes} bytes), {count} released facts: {elapsed:?}");
        });
    }
}
fn old_interruptions(conn: &Connection, project: &str, fact: i64) -> i64 {
    conn.query_row(
        "SELECT COALESCE(SUM((state = ?4) + COALESCE(json_extract(request_json, ?5), 0)), 0)
         FROM memory_stage_attempts
         WHERE project_path = ?1 AND stage = ?2
           AND CASE WHEN typeof(request_json) = 'text' AND json_valid(request_json)
                    THEN json_type(request_json, ?3) END IS NOT NULL",
        params![
            project,
            STAGE,
            format!("$.factAttempts.\"{fact}\""),
            RELEASED_AT_RESTART,
            TAKEN_UP
        ],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn batch_interruptions_match_the_per_fact_count() {
    let (_dir, db, _) = store_with_candidates();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for n in 0..192 {
            let project = if n % 5 == 0 { "elsewhere" } else { "project" };
            let stage = if n % 7 == 0 { "turn_one" } else { STAGE };
            let state = if n % 3 == 0 { RELEASED_AT_RESTART } else { "resolved" };
            let publication = format!("p{n}");
            tx.execute(
                "INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES (?1,?2,'test')",
                params![publication, project],
            ).unwrap();
            let body = match n % 8 {
                0 => Value::String("not JSON".into()),
                1 => Value::String(r#"{"factAttempts":{"1":0,"1":2,"01":2,"-2":null},"replyTakenUp":3}"#.into()),
                2 => Value::String(r#"{"factAttempts":[1,2,null],"replyTakenUp":2}"#.into()),
                _ => {
                    let mut attempts = serde_json::Map::new();
                    for j in 0..4 {
                        attempts.insert(((n * (j + 3) + j) % 17 - 3).to_string(), json!(j));
                    }
                    let mut request = json!({"factAttempts": attempts});
                    if n % 4 != 0 {
                        request["replyTakenUp"] = json!(n % 6);
                    }
                    Value::String(request.to_string())
                }
            };
            let body = body.as_str().unwrap();
            let data = if n % 11 == 0 {
                rusqlite::types::Value::Blob(body.as_bytes().to_vec())
            } else {
                rusqlite::types::Value::Text(body.to_owned())
            };
            tx.execute(
                "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
                 VALUES(?1,?2,?1,1,?3,'test','pi','ck-mc:runner',?4,?5,1)",
                params![publication, project, stage, state, data],
            ).unwrap();
        }
        let ids = (-4_i64..=20).map(|id| id.to_string()).collect();
        for project in ["project", "elsewhere", "empty"] {
            let counts = interruptions(&tx, project, &ids).unwrap();
            for fact in -4..=20 {
                assert_eq!(counts[&fact.to_string()], old_interruptions(&tx, project, fact), "{project}, fact {fact}");
            }
        }
    });
}

#[tokio::test]
async fn restart_counts_releases_earlier_in_the_same_transaction() {
    let (_dir, db, job) = store_with_candidates();
    let facts = turn_facts(&db, &job).unwrap();
    let sample = prepare(&db, &job, &Carrier::of(&job), &facts, None, None)
        .await
        .unwrap()
        .unwrap();
    db.with_connection(|conn| {
        let target = facts[0].id;
        let request = json!({"factAttempts": {target.to_string(): 0}, "replyTakenUp": FREE_RESTARTS - 1});
        conn.execute(
            "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
             SELECT 'earlier',project_path,publication_id,run_attempt+1,stage,session_id,harness,carrier,'sending',?2,1
             FROM memory_stage_attempts WHERE stage_key=?1",
            params![sample.stage, request.to_string()],
        ).unwrap();
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json=json_remove(request_json, '$.visibilityProcess') WHERE stage_key=?1",
            [&sample.stage],
        ).unwrap();
        assert_eq!(old_interruptions(conn, &job.project, target), FREE_RESTARTS - 1);
        release_at_restart(conn).unwrap();
        let attempts = |fact| conn.query_row("SELECT fact_attempts FROM memory_pending_facts WHERE id=?1", [fact], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(attempts(target), 1);
        for other in facts.iter().skip(1) {
            assert_eq!(attempts(other.id), 0);
        }
    });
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

#[tokio::test(start_paused = true)]
async fn only_lost_facts_cannot_start_a_second_turn_but_can_ride_with_other_facts() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};

    for (other, selected) in [
        (None, vec![]),
        (Some("new"), vec![3, 1, 2]),
        (Some("revoked"), vec![2, 1]),
    ] {
        let (_dir, db, mut job) = store_with_candidates();
        job.continuation.publication_id.push_str("-next");
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES (?1, 'project', 'head', 2, 1)",
                [&job.continuation.publication_id],
            )?;
            conn.execute("UPDATE memory_pending_facts SET reason = 'outcome_unknown', fact_attempts = 1", [])?;
            if other == Some("revoked") {
                conn.execute("UPDATE memory_pending_facts SET reason = 'turn_two_revoked' WHERE id = 2", [])?;
            }
            if other == Some("new") {
                conn.execute(
                    "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
                     VALUES ('project', ?1, 0, 'CONSTRAINTS', 'Verify the new artifacts.')",
                    [&job.continuation.publication_id],
                )?;
            }
            Ok::<_, rusqlite::Error>(())
        }).unwrap();
        let actual: Vec<_> = turn_facts(&db, &job)
            .unwrap()
            .into_iter()
            .map(|fact| fact.id)
            .collect();
        assert_eq!(actual, selected, "{other:?}");
        let client = Client::new(vec![active()], vec![completed("not a decision")]);
        let _ = run(&client, &db, &job).await;
        assert_eq!(
            client.sends.lock().unwrap().len(),
            usize::from(other.is_some()),
            "{other:?}"
        );
        if other.is_none() {
            assert_eq!(
                ledger(&db),
                (vec![("retryable".into(), 1, None); 2], vec![])
            );
        }
    }
}

#[test]
fn second_turn_distinguishes_lost_answers_from_known_releases() {
    for reason in [
        "outcome_unknown",
        "check_outcome_unknown",
        "released_at_restart",
        "payer_changed",
        "too_old",
        "child_age_unknown",
        "carrier_unreachable",
    ] {
        assert!(lost_answer(Some(reason)), "{reason}");
    }
    for reason in [
        "turn_two_revoked",
        "transport_failed",
        "stage2_transport",
        "malformed_check",
        "saved_reply_unclaimed",
        RELEASED_ON_PACK_CHANGE,
    ] {
        assert!(!lost_answer(Some(reason)), "{reason}");
    }
    assert!(!lost_answer(None), "a new fact can start a send");
}

#[tokio::test(start_paused = true)]
async fn lost_backlog_does_not_starve_a_known_failure_from_another_chat() {
    let (_dir, db, mut job) = store_with_candidates();
    let source = job.continuation.publication_id.clone();
    job.continuation.publication_id.push_str("-next");
    db.with_connection(|conn| {
        for (id, chat, order) in [
            ("known", "other-chat", 2),
            (job.continuation.publication_id.as_str(), "head", 3),
        ] {
            conn.execute(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES (?1, 'project', ?2, ?3, 1)",
                params![id, chat, order],
            )?;
        }
        conn.execute(
            "UPDATE memory_pending_facts SET reason = 'outcome_unknown', fact_attempts = 1",
            [],
        )?;
        for slot in 2..RETRY_BACKLOG_PER_RUN + 2 {
            conn.execute(
                "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, reason, fact_attempts)
                 VALUES ('project', ?1, ?2, 'CONSTRAINTS', 'Lost equipment fact.', 'outcome_unknown', 1)",
                params![source, slot as i64],
            )?;
        }
        conn.execute(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, reason, fact_attempts)
             VALUES ('project', 'known', 0, 'CONSTRAINTS', 'Check the fixtures.', 'transport_failed', 1)",
            [],
        )?;
        Ok::<_, rusqlite::Error>(())
    }).unwrap();
    let selected = turn_facts(&db, &job).unwrap();
    assert_eq!(selected.len(), RETRY_BACKLOG_PER_RUN);
    assert_eq!(selected[0].publication, "known");
    assert!(selected[1..].iter().all(|fact| fact.publication == source));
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
        "CREATE TABLE attribution_facts (fact_id TEXT, deletion_fence TEXT);
         CREATE TABLE memory_stage_attempts (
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
async fn turn_two_does_not_journal_a_reply_that_quotes_deleted_input() {
    use crate::attribution::Attribution;
    use mc_db::side_chats::{self, Fence, Scope};
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let carrier = Carrier::of(&job("opencode2"));
    let child = carrier.child(&carrier.child).session;
    let project = carrier.project.as_deref().unwrap();
    let scope = Scope::Project(project);
    let fence = db
        .with_connection(|conn| Fence::capture(conn, &[scope]))
        .unwrap();
    assert!(Attribution {
        db: &db,
        purpose: &carrier.purpose(),
        deletion_fence: Some(&fence)
    }
    .record(&child));
    db.with_connection(|conn| {
        conn.execute("INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES ('pub',?1,'head')", [project]).unwrap();
        conn.execute("INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
              VALUES ('send',?1,'pub',1,'turn_two','head','pi','ck-mc:test','sending','{}',1)", [project]).unwrap();
        let tx = conn.transaction().unwrap();
        side_chats::deleted(&tx, &[scope], crate::memory_writes::now_ms()).unwrap();
        tx.commit().unwrap();
        let reply = run::Reply {text: "The deleted Zephyr access procedure.".into(), length_capped: false, steps: None};
        record_reply(conn, "send", &carrier, &reply).unwrap();
        let stored: (String, Option<String>) = conn.query_row("SELECT state,reply_json FROM memory_stage_attempts WHERE stage_key='send'", [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
        assert_eq!(stored, ("sending".into(), None), "the stale reply must never enter the journal");
    });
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
fn a_project_removal_keeps_its_chat_excerpt_out_of_scoring() {
    let (_dir, db, _) = store_with_candidates();
    scoring_items_with_moved_memories(&db);
    db.with_connection(|conn| {
        assert_eq!(
            due_items(conn, "project", 4, &Reader::default()).unwrap(),
            [1]
        );
        conn.execute(
            "INSERT INTO project_removal_chats(removal_id,computer,session,state)
                      VALUES ('removal','local','head','started')",
            [],
        )
        .unwrap();
        assert!(due_items(conn, "project", 4, &Reader::default())
            .unwrap()
            .is_empty());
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
        include_str!("../../../../mc-module/testdata/turn-two-scoring-without-moved-memory.json")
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
            None,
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
async fn send_reply_contract_recovered_fact_check_applies_the_paused_runs_verdict_once() {
    fact_check_survives_restart(crate::client::Payer::Unnamed, None).await;
}

#[tokio::test(start_paused = true)]
async fn payer_fact_check_recovery_uses_the_payer_saved_before_restart() {
    use crate::client::Payer;
    fact_check_survives_restart(
        Payer::project(Some("first")),
        Some(Payer::project(Some("next"))),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn payer_second_turn_rests_on_its_ids_and_only_setup_reads_it_after_restart() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};
    use cortexkit_role_llm_runner::run::{RunError, RunResult};

    let (_dir, db, job) = store_with_candidates();
    let ended = RunResult::new("run", "error").with_error(RunError::new(
        "permanent",
        "the parent scope ended",
        crate::summary::payer::ENDED,
    ));
    let before = Client::new(vec![active()], vec![ended]);
    assert_eq!(run(&before, &db, &job).await, Outcome::InFlight);
    let send_id = before.sends.lock().unwrap()[0].1.send_id.clone();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json=json_set(request_json, '$.visibilityProcess', 'before restart') WHERE state='sending'",
            [],
        ).unwrap();
        release_at_restart(conn).unwrap();
        let ids: (String, String) = conn.query_row(
            "SELECT json_extract(request_json, '$.transportSendId'), json_extract(request_json, '$.payerRunId')
             FROM memory_stage_attempts WHERE state='sending'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(ids, (send_id, "run".into()));
    });
    let reply = json!({"result": {"step": "turn_two", "decisions": [
        {"fact_id": 1, "action": "new", "check": "new fact"},
        {"fact_id": 2, "action": "new", "check": "new fact"}
    ]}})
    .to_string();
    let after = Client::new(vec![active()], vec![completed(reply)]);
    assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
    assert!(after.reads.lock().unwrap().is_empty());
    assert_eq!(
        PAYER_WAKE
            .scope((), recover(&after, &db, &job))
            .await
            .unwrap(),
        None
    );
    assert_eq!(*after.reads.lock().unwrap(), ["run"]);
    assert!(after.sends.lock().unwrap().is_empty());
    assert_recovery_applied_once(&db);
}

async fn park_second_turn(db: &ContextDb, job: &Job) -> String {
    use crate::summary::run::never_ran_tests::{active, Client};
    let client = Client::new(vec![active()], vec![payer_ended()]);
    assert_eq!(run(&client, db, job).await, Outcome::InFlight);
    db.with_connection(|conn| conn.query_row(
        "SELECT stage_key FROM memory_stage_attempts WHERE stage='turn_two' AND json_extract(request_json, '$.payerRest')=1",
        [], |r| r.get(0),
    ).unwrap())
}

async fn wake_with_delayed_answer(
    db: &ContextDb,
    job: &Job,
    live: Live,
    while_reading: impl FnOnce(),
) {
    use crate::summary::run::never_ran_tests::{active, completed, Client};
    let reply = json!({"result":{"step":"turn_two","decisions":[
        {"fact_id":1,"action":"new","check":"new fact"},
        {"fact_id":2,"action":"new","check":"new fact"}
    ]}})
    .to_string();
    let mut client = Client::new(vec![active()], vec![completed(reply)]);
    client.hold_result = true;
    let pending = recover_at_setup(&client, db, job, Arc::default(), live);
    tokio::pin!(pending);
    tokio::select! { biased;
        _ = client.read_started.notified() => {},
        result = &mut pending => panic!("expected a pending read, got {result:?}"),
    }
    while_reading();
    client.result_release.notify_one();
    pending.await;
    assert_eq!(client.reads.lock().unwrap().as_slice(), ["run"]);
    assert!(client.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_wake_never_saves_a_reply_carried_into_a_chat_removal() {
    for close_chat in [
        "INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES ('head','retired','deleting',1)",
        "INSERT INTO project_removal_chats(removal_id,computer,session,state) VALUES ('removal','local','head','started')",
    ] {
        let (_dir, db, job) = store_with_candidates();
        park_second_turn(&db, &job).await;
        wake_with_delayed_answer(&db, &job, Live::default(), || {
            // The chat is closed, but row-by-row erasure has not reached the
            // reservations or the parked stage yet.
            let other = Connection::open(&db.path).unwrap();
            other.execute(close_chat, []).unwrap();
            assert_eq!(only_stage(&db).state, "sending");
            assert_eq!(ledger(&db).0.len(), 2);
        }).await;
        let row = only_stage(&db);
        assert!(row.reply.is_none(), "a reply with closed material was saved");
        assert_eq!(row.state, "revoked");
        assert_eq!(row.request["prompt"], Value::Null);
        assert_eq!(ledger(&db).0, vec![("retryable".into(), 0, None); 2]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_wake_never_saves_a_reply_from_the_old_pack() {
    let (_dir, db, job) = store_with_candidates();
    park_second_turn(&db, &job).await;
    let live = Live::default();
    let context = other_choice_with_the_same_tags();
    wake_with_delayed_answer(&db, &job, live.clone(), || {
        live.update(
            &context,
            crate::memory_levels::Authority::from_context(&context).as_ref(),
        );
    })
    .await;
    let row = only_stage(&db);
    assert!(
        row.reply.is_none(),
        "a reply under stale authority was saved"
    );
    assert_eq!(row.state, RELEASED_ON_PACK_CHANGE);
    assert_eq!(ledger(&db).0, vec![("retryable".into(), 1, None); 2]);
}

fn age_parked_send_by_a_day(db: &ContextDb, stage: &str) {
    let started = mc_base::wall_clock::app_read_ms() as i64 - UNREACHABLE_MAX_AGE_MS - 1_000;
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET started_at = ?2 WHERE stage_key = ?1",
            params![stage, started],
        )
    })
    .unwrap();
}

#[tokio::test]
async fn an_expired_rest_loses_its_prompt_before_the_failed_send_retention_limit() {
    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    age_parked_send_by_a_day(&db, &stage);
    assert!(only_stage(&db).request["prompt"]
        .as_str()
        .is_some_and(|text| !text.is_empty()));
    release_unclaimed(&db).unwrap();
    let row = only_stage(&db);
    assert_eq!(row.state, RELEASED_AT_RESTART);
    assert_eq!(row.request["prompt"], Value::Null);
}

#[tokio::test]
async fn setup_leaves_a_rest_with_no_addressable_child_for_upkeep() {
    use crate::summary::run::never_ran_tests::{active, Client};
    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    age_parked_send_by_a_day(&db, &stage);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET child_session_id = NULL WHERE stage_key = ?1",
            [&stage],
        )
    })
    .unwrap();
    let client = Client::new(vec![active()], vec![]);
    assert_eq!(
        PAYER_WAKE
            .scope((), recover(&client, &db, &job))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        ledger(&db),
        (
            vec![("in_flight".into(), 0, Some(stage)); 2],
            vec!["sending".into()]
        )
    );
    assert!(client.reads.lock().unwrap().is_empty());
    assert!(client.sends.lock().unwrap().is_empty());
    release_unclaimed(&db).unwrap();
    assert_eq!(
        ledger(&db),
        (
            vec![("retryable".into(), 0, None); 2],
            vec![RELEASED_AT_RESTART.into()]
        )
    );
}

#[tokio::test]
async fn stale_pack_recovery_leaves_a_reply_won_by_another_writer() {
    use crate::summary::run::never_ran_tests::{active, Client};
    use std::{cell::RefCell, sync::mpsc, thread};

    type Commit = (mpsc::Sender<()>, mpsc::Receiver<()>);
    thread_local! { static OTHER_WRITER: RefCell<Option<Commit>> = const { RefCell::new(None) }; }
    fn let_other_writer_commit(_: i32) -> bool {
        OTHER_WRITER.with(|writer| {
            writer.borrow_mut().take().is_some_and(|(commit, done)| {
                commit.send(()).is_ok() && done.recv_timeout(Duration::from_secs(5)).is_ok()
            })
        })
    }

    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    db.with_connection(|conn| conn.execute(
        "UPDATE memory_stage_attempts SET request_json=json_set(request_json, ?2, 'old pack') WHERE stage_key=?1",
        params![stage, format!("$.{PACK_DIGEST}")],
    )).unwrap();
    let (ready, wait_for_write) = mpsc::channel();
    let (commit, wait_for_commit) = mpsc::channel();
    let (done, wait_for_done) = mpsc::channel();
    let path = db.path.clone();
    let winning_stage = stage.clone();
    let writer = thread::spawn(move || {
        let mut conn = Connection::open(path).unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "UPDATE memory_stage_attempts SET state='replied', reply_json=?2,
                request_json=json_remove(request_json, '$.payerRest') WHERE stage_key=?1",
            params![
                winning_stage,
                json!({"text":"the other writer's reply"}).to_string()
            ],
        )
        .unwrap();
        ready.send(()).unwrap();
        if wait_for_commit
            .recv_timeout(Duration::from_secs(5))
            .is_err()
        {
            return false;
        }
        tx.commit().unwrap();
        done.send(()).unwrap();
        true
    });
    wait_for_write.recv_timeout(Duration::from_secs(5)).unwrap();
    // The WAL reader still sees the stage in sending state. The busy callback
    // lets the other writer commit only after recovery tries to release it.
    assert_eq!(only_stage(&db).state, "sending");
    OTHER_WRITER.with(|writer| *writer.borrow_mut() = Some((commit, wait_for_done)));
    db.with_connection(|conn| conn.busy_handler(Some(let_other_writer_commit)))
        .unwrap();
    let client = Client::new(vec![active()], vec![]);
    let result = recover_one(&client, &db, &job, &stage).await;
    OTHER_WRITER.with(|writer| drop(writer.borrow_mut().take()));
    db.with_connection(|conn| conn.busy_timeout(crate::context_db::CONTEXT_BUSY_TIMEOUT))
        .unwrap();
    assert!(
        writer.join().unwrap(),
        "recovery did not wait for the other writer"
    );
    assert_eq!(result.unwrap(), None);
    let row = only_stage(&db);
    assert_eq!(row.state, "replied");
    assert_eq!(row.reply.unwrap()["text"], "the other writer's reply");
    assert_eq!(ledger(&db).0, vec![("in_flight".into(), 0, Some(stage)); 2]);
    assert!(client.reads.lock().unwrap().is_empty());
}

fn payer_ended() -> cortexkit_role_llm_runner::run::RunResult {
    use cortexkit_role_llm_runner::run::{RunError, RunResult};
    RunResult::new("run", "error").with_error(RunError::new(
        "permanent",
        "the parent scope ended",
        crate::summary::payer::ENDED,
    ))
}

#[tokio::test]
async fn upkeep_releases_an_old_payer_rest_with_the_restart_charge() {
    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET started_at=1,
                      request_json = json_set(request_json, ?2, ?3) WHERE stage_key=?1",
            params![stage, TAKEN_UP, FREE_RESTARTS],
        )
        .unwrap();
    });
    release_unclaimed(&db).unwrap();
    assert_eq!(
        ledger(&db),
        (
            vec![("retryable".into(), 1, None); 2],
            vec![RELEASED_AT_RESTART.into()]
        )
    );
    assert_eq!(only_stage(&db).request["prompt"], Value::Null);
    release_unclaimed(&db).unwrap();
    assert_eq!(ledger(&db).0, vec![("retryable".into(), 1, None); 2]);
}

#[tokio::test(start_paused = true)]
async fn a_wake_protects_an_old_rest_from_age_but_not_from_a_move_or_delete() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};
    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET started_at=1 WHERE stage_key=?1",
            [&stage],
        )
        .unwrap();
    });
    let mut client = Client::new(vec![active()], vec![completed("unused reply")]);
    client.hold_result = true;
    let pending = PAYER_WAKE.scope((), recover(&client, &db, &job));
    tokio::pin!(pending);
    tokio::select! { biased;
        _ = client.read_started.notified() => {},
        result = &mut pending => panic!("expected a pending read, got {result:?}"),
    }
    release_unclaimed(&db).unwrap();
    assert_eq!(only_stage(&db).state, "sending");
    let mut other_connection = Connection::open(&db.path).unwrap();
    let tx = other_connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    give_up_unclaimed_keys(&tx, &[stage]).unwrap();
    tx.commit().unwrap();
    let closed_request = only_stage(&db).request;
    client.result_release.notify_one();
    pending.await.unwrap();
    assert_eq!(
        ledger(&db),
        (
            vec![("retryable".into(), 0, None); 2],
            vec![RELEASED_AT_RESTART.into()]
        )
    );
    assert!(only_stage(&db).reply.is_none());
    assert_eq!(only_stage(&db).request, closed_request);
    assert_eq!(
        PAYER_WAKE
            .scope((), recover(&client, &db, &job))
            .await
            .unwrap(),
        None
    );
    assert_eq!(client.reads.lock().unwrap().len(), 1);
    assert!(client.sends.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_wake_that_finds_no_reply_does_not_make_an_old_rest_younger() {
    use crate::summary::run::never_ran_tests::{active, Client};
    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET started_at=1 WHERE stage_key=?1",
            [&stage],
        )
        .unwrap();
    });
    let client = Client::new(vec![active()], vec![payer_ended()]);
    PAYER_WAKE
        .scope((), recover(&client, &db, &job))
        .await
        .unwrap();
    assert_eq!(client.reads.lock().unwrap().len(), 1);
    assert_eq!(only_stage(&db).state, "sending", "the rest goes on");
    release_unclaimed(&db).unwrap();
    assert_eq!(ledger(&db).0, vec![("retryable".into(), 0, None); 2]);
}

#[tokio::test(start_paused = true)]
async fn a_payer_wake_cannot_store_a_reply_for_a_replaced_send() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};
    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    let mut client = Client::new(vec![active()], vec![completed("old reply")]);
    client.hold_result = true;
    let pending = PAYER_WAKE.scope((), recover(&client, &db, &job));
    tokio::pin!(pending);
    tokio::select! { biased;
        _ = client.read_started.notified() => {},
        result = &mut pending => panic!("expected a pending read, got {result:?}"),
    }
    let other_connection = Connection::open(&db.path).unwrap();
    other_connection.execute("UPDATE memory_stage_attempts SET request_json=json_set(request_json,'$.transportSendId','replacement') WHERE stage_key=?1", [&stage]).unwrap();
    client.result_release.notify_one();
    pending.await.unwrap();
    let row = only_stage(&db);
    assert_eq!(row.state, "sending");
    assert!(row.reply.is_none());
}

#[tokio::test(start_paused = true)]
async fn two_payer_wakes_can_read_but_only_one_can_store_its_reply() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};
    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    let row = only_stage(&db);
    let carrier = Carrier::of(&job);
    let mut slow = Client::new(vec![active()], vec![completed("second reply")]);
    slow.hold_result = true;
    // Both wakes read the same row, as two processes could before either
    // result arrives. Calling the wake directly bypasses the local guard.
    let pending = wake_payer(&slow, &db, PayerRest::of(&stage, &row), &row, &carrier);
    tokio::pin!(pending);
    tokio::select! { biased;
        _ = slow.read_started.notified() => {},
        _ = &mut pending => panic!("expected a pending read"),
    }
    let fast = Client::new(vec![active()], vec![completed("first reply")]);
    assert!(matches!(
        wake_payer(&fast, &db, PayerRest::of(&stage, &row), &row, &carrier)
            .await
            .unwrap(),
        PayerWake::Replied
    ));
    slow.result_release.notify_one();
    assert!(matches!(pending.await.unwrap(), PayerWake::LostRace));
    let saved = only_stage(&db);
    assert_eq!(saved.state, "replied");
    assert_eq!(saved.reply.unwrap()["text"], "first reply");
    assert!(saved.request.get("payerRest").is_none());
}

#[tokio::test]
async fn taking_up_a_saved_reply_compares_the_last_owner() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};
    let (_dir, db, job) = store_with_candidates();
    let stage = park_second_turn(&db, &job).await;
    let row = only_stage(&db);
    let carrier = Carrier::of(&job);
    let client = Client::new(vec![active()], vec![completed("saved reply")]);
    assert!(matches!(
        wake_payer(&client, &db, PayerRest::of(&stage, &row), &row, &carrier)
            .await
            .unwrap(),
        PayerWake::Replied
    ));
    db.with_connection(|conn| conn.execute(
        "UPDATE memory_stage_attempts SET request_json=json_set(request_json, '$.visibilityProcess','past owner') WHERE stage_key=?1",
        [&stage],
    )).unwrap();
    let saved = only_stage(&db);
    assert!(take_up(&db, &stage, &saved).unwrap());
    assert!(!take_up(&db, &stage, &saved).unwrap());
    assert_eq!(only_stage(&db).request["replyTakenUp"], 1);
}

#[tokio::test]
async fn a_second_turn_cannot_reserve_a_stale_selection_after_retire_closes_its_chat() {
    let (_dir, db, job) = store_with_candidates();
    let facts = turn_facts(&db, &job).unwrap();
    assert_eq!(facts.len(), 2);
    db.with_connection(|conn| {
        conn.execute("INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES ('head','retired','deleting',1)", []).unwrap();
    });
    assert!(turn_facts(&db, &job).unwrap().is_empty());
    assert!(prepare(&db, &job, &Carrier::of(&job), &facts, None, None)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        ledger(&db),
        (vec![("retryable".into(), 0, None); 2], vec![])
    );
}

#[tokio::test(start_paused = true)]
async fn a_send_cannot_park_while_its_material_is_being_deleted() {
    use crate::summary::run::never_ran_tests::{active, Client};
    let (_dir, db, job) = store_with_candidates();
    let mut client = Client::new(vec![active()], vec![payer_ended()]);
    client.hold_result = true;
    let pending = run(&client, &db, &job);
    tokio::pin!(pending);
    tokio::select! { biased;
        _ = client.read_started.notified() => {},
        result = &mut pending => panic!("expected a pending read, got {result:?}"),
    }
    db.with_connection(|conn| {
        conn.execute("INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES ('head','retired','deleting',1)", []).unwrap();
    });
    client.result_release.notify_one();
    assert_eq!(pending.await, Outcome::InFlight);
    assert_eq!(
        ledger(&db),
        (
            vec![("retryable".into(), 0, None); 2],
            vec!["revoked".into()]
        )
    );
    assert_eq!(only_stage(&db).request["prompt"], Value::Null);
}

async fn fact_check_survives_restart(
    payer: crate::client::Payer,
    next: Option<crate::client::Payer>,
) {
    use crate::summary::run::never_ran_tests::{
        active, completed, restart_reply, restart_result, Client,
    };
    use cortexkit_role_llm_runner::send::SendReply;
    let (_dir, db, mut job) = store_with_candidates();
    job.continuation.child.payer = payer.clone();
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
    if !payer.is_unnamed() {
        assert_eq!(request()["payer"], json!(payer));
    }
    assert_eq!(before.sends.lock().unwrap()[1].1.send_id, open_check.0);
    if let Some(next) = next {
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityProcess', 'before restart')
                 WHERE state = 'replied'",
                [],
            ).unwrap();
            release_at_restart(conn).unwrap();
        });
        job.continuation.child.payer = next;
    }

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
    assert_eq!(sends[0].0.payer, payer);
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
        Answer::RefuseSpend(reset),
    ] {
        let (_dir, db, job) = store_with_candidates();
        let mut client = Client::new(answer);
        client.covered_runner = true;
        client.covered_router = true;
        let outcome = run(&client, &db, &job).await;
        assert_eq!(outcome, Outcome::Requeued);
        assert_eq!(ledger(&db), (untouched(), vec!["revoked".to_owned()]));
        assert_eq!(*client.sends.lock().unwrap(), 1);
        assert!(
            client.requests.lock().unwrap().is_empty(),
            "turn two must not select another model"
        );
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
