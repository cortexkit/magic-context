use super::*;
use crate::summary::run::never_ran_tests::{active, completed, Client};
use cortexkit_role_llm_runner::run::{states, RunResult};

fn active_run() -> RunResult {
    RunResult::new("run", states::ACTIVE)
}

fn cancellable(results: Vec<RunResult>) -> Arc<Client> {
    let mut client = Client::new(vec![active()], results);
    client.confirms_cancel = true;
    Arc::new(client)
}

async fn waiting_for(client: &Client, reads: usize, work: &mut tokio::task::JoinHandle<Outcome>) {
    while client.reads.lock().unwrap().len() < reads {
        tokio::select! {
            () = client.read_started.notified() => {},
            result = &mut *work => panic!("the stage returned {result:?} before model read {reads}"),
        }
    }
}

fn new_reply(ids: &[i64]) -> RunResult {
    completed(
        json!({"result":{"step":"turn_two","decisions": ids.iter().map(|id|
        json!({"fact_id": id, "action":"new", "check":"new fact"})
    ).collect::<Vec<_>>()}})
        .to_string(),
    )
}

fn assert_retried_facts_applied_once(db: &ContextDb) {
    let (facts, stages) = ledger(db);
    assert_eq!(facts, vec![("applied".into(), 1, None); 2]);
    assert_eq!(stages.len(), 2);
    assert!(stages.iter().any(|stage| stage == "transport_failed"));
    assert!(stages.iter().any(|stage| stage == "resolved"));
    db.with_connection(|conn| {
        let applied = conn.query_row(
            "SELECT COUNT(*) FROM memory_decision_receipts WHERE json_extract(receipt_json, '$.state') = 'applied'",
            [], |row| row.get::<_, i64>(0),
        )?;
        assert_eq!(applied, 2);
        Ok::<(), rusqlite::Error>(())
    }).unwrap();
}

#[tokio::test(start_paused = true)]
async fn stop_session_deadline_stage_retry_allocates_a_new_runner_send_id() {
    let (_dir, db, job) = store_with_candidates();
    let timed_out = cancellable(vec![active_run()]);
    assert!(matches!(
        run(timed_out.as_ref(), &db, &job).await,
        Outcome::Failed(_)
    ));
    assert_eq!(*timed_out.cancels.lock().unwrap(), ["run"]);
    assert_eq!(
        ledger(&db),
        (
            vec![("retryable".into(), 1, None); 2],
            vec!["transport_failed".into()]
        )
    );

    let next = Client::new(vec![active()], vec![new_reply(&[1, 2])]);
    assert_eq!(run(&next, &db, &job).await, Outcome::Resolved);
    assert_ne!(
        timed_out.sends.lock().unwrap()[0].1.send_id,
        next.sends.lock().unwrap()[0].1.send_id
    );
    assert_retried_facts_applied_once(&db);
    assert_eq!(run(&next, &db, &job).await, Outcome::NothingToSend);
    assert_eq!(next.sends.lock().unwrap().len(), 1);
}

fn other_publication(db: &ContextDb, job: &Job) -> Job {
    let mut other = job.clone();
    other.owner.session = "other".into();
    other.continuation.publication_id = format!("{}-other", job.continuation.publication_id);
    other.continuation.child.session.session = "other-summary".into();
    db.with_connection(|conn| conn.execute(
        "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
         SELECT ?1, 'project', 'other', MAX(commit_order) + 1, ?2 FROM memory_publications",
        params![other.continuation.publication_id, crate::memory_writes::now_ms()],
    )).unwrap();
    other
}

fn candidate(db: &ContextDb, job: &Job, content: &str) -> i64 {
    db.with_connection(|conn| {
        conn.execute("INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content) VALUES ('project', ?1, 0, 'CONSTRAINTS', ?2)", params![job.continuation.publication_id, content])?;
        Ok::<i64, rusqlite::Error>(conn.last_insert_rowid())
    }).unwrap()
}

async fn reserve_for_recovery(db: &ContextDb, job: &Job, order: i64) -> String {
    let facts = turn_facts(db, job).unwrap();
    let reserved = prepare(db, job, &Carrier::of(job), &facts, None, None)
        .await
        .unwrap()
        .unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET started_at = ?1 WHERE stage_key = ?2",
            params![order, reserved.stage],
        )
    })
    .unwrap();
    reserved.stage
}

#[tokio::test(start_paused = true)]
async fn stop_session_stops_b_without_settling_a_saved_reply() {
    let (_dir, db, a) = store_with_candidates();
    let staged = reserve_for_recovery(&db, &a, 1).await;
    let reply = run::Reply {
        text: json!({"result":{"step":"turn_two","decisions":[
            {"fact_id":1,"action":"new","check":"new fact"},
            {"fact_id":2,"action":"new","check":"new fact"}
        ]}})
        .to_string(),
        length_capped: false,
        steps: None,
    };
    db.with_connection(|conn| record_reply(conn, &staged, &Carrier::of(&a), &reply))
        .unwrap();
    let mut b = other_publication(&db, &a);
    let b_fact = candidate(
        &db,
        &b,
        "The other chat's candidate waits for its own turn.",
    );
    // Stop B during preparation, before it dispatches a fresh send.
    b.authority = Some(super::super::workspace_tests::authority(Some("stop-b")));
    let mut runner = Client::new(vec![active()], vec![new_reply(&[b_fact])]);
    runner.hold_workspace = true;
    let (db, runner, sessions) = (
        Arc::new(db),
        Arc::new(runner),
        Arc::new(Sessions::default()),
    );
    let mut work = tokio::spawn({
        let (db, runner, sessions, b) = (db.clone(), runner.clone(), sessions.clone(), b.clone());
        async move { run_tracked(runner.as_ref(), &db, &b, sessions).await }
    });
    tokio::select! {
        () = runner.workspace_started.notified() => {},
        result = &mut work => panic!("expected preparation, got {result:?}"),
    }
    assert_eq!(
        sessions
            .stop(b.owner.clone(), "stop-b".into())
            .await
            .items
            .len(),
        1
    );
    runner.workspace_release.notify_one();
    assert_eq!(work.await.unwrap(), Outcome::Stopped);
    assert!(runner.sends.lock().unwrap().is_empty());
    assert!(runner.cancels.lock().unwrap().is_empty());
    assert_eq!(
        ledger(&db).0[0],
        ("in_flight".into(), 0, Some(staged.clone()))
    );
    // The reply is more than a day old, so a restart hands A's facts back to
    // the backlog without applying it.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityProcess', 'an earlier process') WHERE stage_key = ?1",
            params![staged],
        )
    })
    .unwrap();
    let restarted = super::super::restart_tests::restart(&db);
    assert!(restarted.runner_client().sends.lock().unwrap().is_empty());
    assert_eq!(
        ledger(&db).0,
        [
            ("retryable".into(), 0, None),
            ("retryable".into(), 0, None),
            ("retryable".into(), 0, None)
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn stop_session_lists_b_when_its_fresh_memory_step_is_preparing() {
    let (_dir, db, mut b) = store_with_candidates();
    b.authority = Some(super::super::workspace_tests::authority(Some(
        "stop-session-preparation-fixture",
    )));
    let mut runner = Client::new(vec![active()], vec![new_reply(&[1, 2])]);
    runner.hold_workspace = true;
    let (db, runner, sessions) = (
        Arc::new(db),
        Arc::new(runner),
        Arc::new(Sessions::default()),
    );
    let mut work = tokio::spawn({
        let (db, runner, sessions, b) = (db.clone(), runner.clone(), sessions.clone(), b.clone());
        async move { run_tracked(runner.as_ref(), &db, &b, sessions).await }
    });
    tokio::select! {
        () = runner.workspace_started.notified() => {},
        result = &mut work => panic!("expected preparation, got {result:?}"),
    }
    let reply = sessions
        .stop(b.owner.clone(), "stop-preparation".into())
        .await;
    assert_eq!(reply.items.len(), 1);
    assert_eq!(reply.items[0].kind, "memory_step");
    assert_eq!(reply.items[0].outcome, "stopped");
    assert!(reply.items[0].id.is_none());
    runner.workspace_release.notify_one();
    assert_eq!(work.await.unwrap(), Outcome::Stopped);
    assert!(runner.sends.lock().unwrap().is_empty());
    assert_eq!(ledger(&db), (untouched(), vec![]));
}

#[tokio::test(start_paused = true)]
async fn stop_session_stops_later_a_stages_but_b_can_still_send() {
    let (_dir, db, a) = store_with_candidates();
    let db = Arc::new(db);
    let first = reserve_for_recovery(&db, &a, 1).await;
    let mut later_a = other_publication(&db, &a);
    later_a.owner = a.owner.clone();
    let next_a = candidate(&db, &later_a, "Later fact for the same owner.");
    let second = reserve_for_recovery(&db, &later_a, 2).await;
    let b = other_publication(&db, &later_a);
    let b_fact = candidate(&db, &b, "The other chat still files this fact.");
    let (runner, sessions) = (
        cancellable(vec![active_run()]),
        Arc::new(Sessions::default()),
    );
    let mut work = tokio::spawn({
        let (db, runner, sessions) = (db.clone(), runner.clone(), sessions.clone());
        async move { run_tracked(runner.as_ref(), &db, &a, sessions).await }
    });
    waiting_for(&runner, 1, &mut work).await;
    assert_eq!(runner.sends.lock().unwrap()[0].1.send_id, first);
    let reply = sessions.stop(later_a.owner.clone(), "stop-a".into()).await;
    assert_eq!(reply.items.len(), 1);
    assert_eq!(reply.items[0].outcome, "stopped");
    assert_eq!(work.await.unwrap(), Outcome::Stopped);
    assert_eq!(runner.sends.lock().unwrap().len(), 1);
    let next = Client::new(vec![active()], vec![new_reply(&[b_fact])]);
    assert_eq!(
        run_tracked(&next, &db, &b, sessions).await,
        Outcome::Resolved
    );
    assert_eq!(
        next.sends.lock().unwrap()[0].0.session.session,
        "other-summary"
    );
    assert_eq!(
        ledger(&db).0[(next_a - 1) as usize],
        ("in_flight".into(), 0, Some(second))
    );
    assert_eq!(
        ledger(&db).0[(b_fact - 1) as usize],
        ("applied".into(), 0, None)
    );
    assert_eq!(fact_reason(&db, 1).as_deref(), Some("stopped"));
}

fn fact_reason(db: &ContextDb, id: i64) -> Option<String> {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT reason FROM memory_pending_facts WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
    })
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn stop_session_memory_deadline_three_times_is_pinned_without_a_stop() {
    let (_dir, db, job) = store_with_candidates();
    let sessions = Arc::new(Sessions::default());
    for attempt in 1..=4 {
        let capture = crate::test_log::capture();
        let runner = cancellable(vec![active_run()]);
        let result = run_tracked(runner.as_ref(), &db, &job, sessions.clone()).await;
        let (facts, stages) = ledger(&db);
        let charged = attempt.min(3);
        let state = if attempt >= 3 {
            "decided_pending"
        } else {
            "retryable"
        };
        assert_eq!(facts, vec![(state.into(), charged, None); 2]);
        assert_eq!(
            stages,
            vec!["transport_failed".to_owned(); charged as usize]
        );
        assert_eq!(fact_reason(&db, 1).as_deref(), Some("stage2_transport"));
        assert_eq!(fact_reason(&db, 2).as_deref(), Some("stage2_transport"));
        if attempt < 4 {
            assert!(
                matches!(result, Outcome::Failed(ref error) if error == "the second turn failed to send: the run did not finish in time")
            );
            assert_eq!(runner.sends.lock().unwrap().len(), 1);
            assert_eq!(*runner.cancels.lock().unwrap(), ["run"]);
            assert!(capture
                .text()
                .contains("a child run no longer has a reader; cancelled it"));
        } else {
            assert_eq!(result, Outcome::NothingToSend);
            assert!(runner.sends.lock().unwrap().is_empty());
            assert!(runner.cancels.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_three_chats_stop_only_the_active_owner() {
    for reached_b in [false, true] {
        let (_dir, db, a) = store_with_candidates();
        let db = Arc::new(db);
        let stage_a = reserve_for_recovery(&db, &a, 1).await;
        let b = other_publication(&db, &a);
        let b_fact = candidate(&db, &b, "Chat B files this fact.");
        let stage_b = reserve_for_recovery(&db, &b, 2).await;
        let mut c = other_publication(&db, &b);
        c.owner.session = "third".into();
        c.continuation.child.session.session = "third-summary".into();
        let c_fact = candidate(&db, &c, "Chat C files this fact.");
        let sessions = Arc::new(Sessions::default());
        if reached_b {
            let earlier = Client::new(vec![active()], vec![new_reply(&[1, 2])]);
            assert_eq!(recover(&earlier, &db, &a).await.unwrap(), None);
            assert_eq!(earlier.sends.lock().unwrap()[0].1.send_id, stage_a);
        }
        let owner = if reached_b { b.clone() } else { a.clone() };
        let runner = cancellable(vec![active_run()]);
        let (db_run, runner_run, sessions_run) = (db.clone(), runner.clone(), sessions.clone());
        let mut work = tokio::spawn(async move {
            run_tracked(runner_run.as_ref(), &db_run, &owner, sessions_run).await
        });
        waiting_for(&runner, 1, &mut work).await;
        assert_eq!(
            runner.sends.lock().unwrap()[0].1.send_id,
            if reached_b { &stage_b } else { &stage_a }.as_str()
        );
        let (reply_a, reply_b) = tokio::join!(biased;
            sessions.stop(a.owner.clone(), "stop-a".into()),
            sessions.stop(b.owner.clone(), "stop-b".into()),
        );
        let (active_reply, untouched) = if reached_b {
            (&reply_b, &reply_a)
        } else {
            (&reply_a, &reply_b)
        };
        assert!(untouched.items.is_empty());
        assert_eq!(active_reply.items.len(), 1);
        assert_eq!(active_reply.items[0].outcome, "stopped");
        assert_eq!(active_reply.items[0].id.as_deref(), Some("run"));
        assert_eq!(work.await.unwrap(), Outcome::Stopped);
        assert_eq!(runner.sends.lock().unwrap().len(), 1);
        assert_eq!(*runner.cancels.lock().unwrap(), ["run"]);
        assert_eq!(sessions.stage_resting(&stage_b), reached_b);
        let fresh = Client::new(vec![active()], vec![new_reply(&[c_fact])]);
        assert_eq!(
            run_tracked(&fresh, &db, &c, sessions.clone()).await,
            Outcome::Resolved
        );
        assert_eq!(
            fresh.sends.lock().unwrap()[0].0.session.session,
            "third-summary"
        );
        let facts = ledger(&db).0;
        assert_eq!(facts[c_fact as usize - 1], ("applied".into(), 0, None));
        if reached_b {
            assert_eq!(facts[b_fact as usize - 1], ("retryable".into(), 1, None));
            assert_eq!(facts[0], ("applied".into(), 0, None));
        } else {
            assert_eq!(
                facts[b_fact as usize - 1],
                ("in_flight".into(), 0, Some(stage_b))
            );
            let next = Client::new(vec![active()], vec![new_reply(&[b_fact])]);
            assert_eq!(
                run_tracked(&next, &db, &b, sessions).await,
                Outcome::NothingToSend
            );
            assert_eq!(
                ledger(&db).0[b_fact as usize - 1],
                ("applied".into(), 0, None)
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_recovered_stage_belongs_to_stored_chat_and_released_facts_rest() {
    for own_resumes in [false, true] {
        let (_dir, db, original) = store_with_candidates();
        let db = Arc::new(db);
        let recovery = other_publication(&db, &original);
        let (_base_dir, base_db, base_job) = store_with_candidates();
        let deadline = cancellable(vec![active_run()]);
        assert!(matches!(
            run(deadline.as_ref(), &base_db, &base_job).await,
            Outcome::Failed(_)
        ));

        let mut interrupted = Client::new(vec![active()], vec![]);
        interrupted.lose_ack_at = Some(1);
        assert_eq!(run(&interrupted, &db, &original).await, Outcome::InFlight);
        let stage = interrupted.sends.lock().unwrap()[0].1.send_id.clone();
        let sessions = Arc::new(Sessions::default());
        let active_client = cancellable(vec![active_run()]);
        let mut work = tokio::spawn({
            let (sessions, db, active, original) = (
                sessions.clone(),
                db.clone(),
                active_client.clone(),
                original.clone(),
            );
            async move { run_tracked(active.as_ref(), &db, &original, sessions).await }
        });
        waiting_for(&active_client, 1, &mut work).await;
        assert_eq!(active_client.sends.lock().unwrap()[0].1.send_id, stage);
        let wrong_owner = sessions.stop(recovery.owner.clone(), "stop".into()).await;
        assert!(wrong_owner.items.is_empty());
        assert!(active_client.cancels.lock().unwrap().is_empty());
        let reply = sessions.stop(original.owner.clone(), "stop".into()).await;
        assert_eq!(reply.items.len(), 1);
        assert_eq!(reply.items[0].kind, "memory_step");
        assert_eq!(reply.items[0].id.as_deref(), Some("run"));
        assert_eq!(reply.items[0].outcome, "stopped");
        assert_eq!(
            work.await.unwrap(),
            Outcome::Stopped,
            "the already-running recovery job cannot re-file the facts"
        );
        assert_eq!(*active_client.cancels.lock().unwrap(), ["run"]);
        assert_eq!(ledger(&db), ledger(&base_db));

        let next = Client::new(vec![active()], vec![new_reply(&[1, 2])]);
        assert_eq!(
            run_tracked(&next, &db, &recovery, sessions.clone()).await,
            Outcome::NothingToSend
        );
        assert_eq!(
            run_tracked(&next, &db, &original, sessions.clone()).await,
            Outcome::NothingToSend
        );
        assert!(next.sends.lock().unwrap().is_empty());
        tokio::time::advance(Duration::from_secs(299)).await;
        assert!(sessions
            .stop(original.owner.clone(), "other-stop".into())
            .await
            .items
            .is_empty());
        assert!(sessions.stage_resting(&stage));
        tokio::time::advance(Duration::from_secs(1)).await;
        let resume = if own_resumes { &original } else { &recovery };
        assert_eq!(
            run_tracked(&next, &db, resume, sessions.clone()).await,
            Outcome::Resolved
        );
        assert_ne!(next.sends.lock().unwrap()[0].1.send_id, stage);
        assert!(!sessions.stage_resting(&stage));
        assert_retried_facts_applied_once(&db);
        assert_eq!(
            run_tracked(&next, &db, resume, sessions).await,
            Outcome::NothingToSend
        );
        assert_eq!(next.sends.lock().unwrap().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_open_stage_is_not_replayed_during_its_rest() {
    let (_dir, db, original) = store_with_candidates();
    let db = Arc::new(db);
    let other = other_publication(&db, &original);
    let sessions = Arc::new(Sessions::default());
    let client = Arc::new(Client::new(vec![active()], vec![active_run()]));
    let mut work = tokio::spawn({
        let (client, db, original, sessions) = (
            client.clone(),
            db.clone(),
            original.clone(),
            sessions.clone(),
        );
        async move { run_tracked(client.as_ref(), &db, &original, sessions).await }
    });
    waiting_for(&client, 1, &mut work).await;
    let stage = client.sends.lock().unwrap()[0].1.send_id.clone();
    let reply = sessions
        .stop(original.owner.clone(), "refused-stop".into())
        .await;
    assert_eq!(reply.items[0].outcome, "could_not_stop");
    assert_eq!(work.await.unwrap(), Outcome::InFlight);
    assert_eq!(ledger(&db).1, ["sending"]);

    let next = Client::new(vec![active()], vec![new_reply(&[1, 2])]);
    assert_eq!(
        run_tracked(&next, &db, &other, sessions.clone()).await,
        Outcome::NothingToSend
    );
    assert_eq!(
        run_tracked(&next, &db, &original, sessions.clone()).await,
        Outcome::NothingToSend
    );
    assert!(next.sends.lock().unwrap().is_empty());
    tokio::time::advance(Duration::from_secs(300)).await;
    assert_eq!(
        run_tracked(&next, &db, &other, sessions.clone()).await,
        Outcome::NothingToSend
    );
    assert!(next.sends.lock().unwrap().is_empty());
    assert_eq!(ledger(&db).1, ["sending"]);
    assert_eq!(
        run_tracked(&next, &db, &original, sessions.clone()).await,
        Outcome::NothingToSend
    );
    assert_eq!(
        next.sends.lock().unwrap()[0].1.send_id,
        stage,
        "an unconfirmed cancel reattaches, not resends under a new ID"
    );
    assert_recovery_applied_once(&db);
    assert_eq!(
        run_tracked(&next, &db, &original, sessions).await,
        Outcome::NothingToSend
    );
    assert_eq!(next.sends.lock().unwrap().len(), 1);
}

async fn rest_facts(sessions: &Arc<Sessions>, owner: SessionRef, facts: Vec<i64>) {
    let (active, started) = tokio::sync::oneshot::channel();
    let (resume, next_check) = tokio::sync::oneshot::channel();
    let task = tokio::spawn({
        let sessions = sessions.clone();
        let owner = owner.clone();
        async move {
            sessions
                .track(
                    &owner,
                    Kind::MemoryStep,
                    Some(("rest-test".into(), facts)),
                    async {
                        active.send(()).unwrap();
                        next_check.await.unwrap();
                        assert!(stop_session::stopping());
                    },
                )
                .await;
        }
    });
    started.await.unwrap();
    let answer = sessions.stop(owner, "rest-facts".into());
    tokio::pin!(answer);
    std::future::poll_fn(|cx| {
        use std::{future::Future, task::Poll};
        assert!(answer.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    resume.send(()).unwrap();
    assert_eq!(answer.await.items[0].outcome, "stopped");
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stop_session_resting_facts_do_not_displace_or_reorder_the_batch() {
    let (_dir, db, original) = store_with_candidates();
    let other = other_publication(&db, &original);
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
                 VALUES ('project', ?1, 0, 'CONSTRAINTS', 'Other first fact.'),
                        ('project', ?1, 1, 'CONSTRAINTS', 'Other second fact.'),
                        ('project', ?1, 2, 'CONSTRAINTS', 'Other third fact.')",
            [&other.continuation.publication_id],
        )
    }).unwrap();
    let ids = |job| {
        turn_facts(&db, job)
            .unwrap()
            .into_iter()
            .map(|fact| fact.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&other), [3, 4, 5, 1, 2]);
    assert_eq!(ids(&original), [1, 2, 3, 4, 5]);
    let sessions = Arc::new(Sessions::default());
    rest_facts(&sessions, original.owner.clone(), vec![1, 4]).await;
    SESSION_STOPS
        .scope(sessions, async {
            assert_eq!(ids(&other), [3, 5, 2]);
            assert_eq!(ids(&original), [2, 3, 5]);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_reservation_rechecks_facts_selected_before_the_rest() {
    let (_dir, db, job) = store_with_candidates();
    let selected = turn_facts(&db, &job).unwrap();
    assert_eq!(selected.len(), 2);
    let prompt_facts = selected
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
                    blocks: vec![],
                    neighbours: vec![],
                },
            )
        })
        .collect();
    let sessions = Arc::new(Sessions::default());
    rest_facts(
        &sessions,
        job.owner.clone(),
        selected.iter().map(|fact| fact.id).collect(),
    )
    .await;
    SESSION_STOPS
        .scope(sessions, async {
            // Selection might predate a stop because prompt assembly awaits.
            let reserved = db
                .with_connection(|conn| {
                    reserve(
                        conn,
                        &job,
                        &Carrier::of(&job),
                        &selected,
                        &prompt_facts,
                        false,
                        None,
                        &Reader::default(),
                        (None, visibility::generation()),
                    )
                })
                .unwrap();
            assert!(reserved.is_none());
            assert_eq!(ledger(&db), (untouched(), vec![]));
        })
        .await;
}

#[tokio::test]
async fn stop_session_fresh_send_while_recovery_holds_the_new_stage() {
    let (_dir, db, job) = store_with_candidates();
    let stage = json!([job.project, job.continuation.publication_id, 1, STAGE]).to_string();
    let claimant = Working::claim(&db, &stage).unwrap();
    let runner = Client::new(vec![active()], vec![new_reply(&[1, 2])]);
    assert_eq!(send(&runner, &db, &job).await.unwrap(), Outcome::InFlight);
    assert!(runner.sends.lock().unwrap().is_empty());
    assert_eq!(
        ledger(&db),
        (
            vec![("in_flight".into(), 0, Some(stage)); 2],
            vec!["reserved".into()]
        )
    );
    drop(claimant);
    assert_eq!(recover(&runner, &db, &job).await.unwrap(), None);
    assert_recovery_applied_once(&db);
}

#[tokio::test]
async fn stop_session_stage_claim_releases_on_future_drop_or_panic() {
    for panic_worker in [false, true] {
        let (_dir, db, job) = store_with_candidates();
        let db = Arc::new(db);
        let facts = turn_facts(&db, &job).unwrap();
        let reserved = prepare(&db, &job, &Carrier::of(&job), &facts, None, None)
            .await
            .unwrap()
            .unwrap();
        let (claimed, waiting) = tokio::sync::oneshot::channel();
        let (unwind, release) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn({
            let db = db.clone();
            let stage = reserved.stage.clone();
            async move {
                let _claim = Working::claim(&db, &stage).unwrap();
                claimed.send(()).unwrap();
                release.await.unwrap();
                panic!("claimant panicked");
            }
        });
        waiting.await.unwrap();
        assert!(Working::claim(&db, &reserved.stage).is_none());
        if panic_worker {
            unwind.send(()).unwrap();
        } else {
            worker.abort();
        }
        assert_eq!(worker.await.unwrap_err().is_panic(), panic_worker);
        let runner = Client::new(vec![active()], vec![new_reply(&[1, 2])]);
        assert_eq!(recover(&runner, &db, &job).await.unwrap(), None);
        assert_eq!(runner.sends.lock().unwrap().len(), 1);
        assert_recovery_applied_once(&db);
    }
}

#[tokio::test]
async fn stop_session_stage_has_one_reader_if_recovery_claimed_it_first() {
    let (_dir, db, job) = store_with_candidates();
    let client = Client::new(vec![active()], vec![new_reply(&[1, 2])]);
    let carrier = Carrier::of(&job);
    let facts = turn_facts(&db, &job).unwrap();
    let reserved = prepare(&db, &job, &carrier, &facts, None, None)
        .await
        .unwrap()
        .unwrap();
    {
        let _claim = Working::claim(&db, &reserved.stage).unwrap();
        assert_eq!(
            send_reserved(&client, &db, &job, &reserved, carrier.clone())
                .await
                .unwrap(),
            Outcome::InFlight
        );
        assert!(client.sends.lock().unwrap().is_empty());
    }
    assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
    assert_eq!(
        send_reserved(&client, &db, &job, &reserved, carrier)
            .await
            .unwrap(),
        Outcome::InFlight
    );
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_recovery_applied_once(&db);
}

const EVIDENCE: &str = "Releases do not need one reviewer any more.";
const KEPT: &str = "Release notes go in the changelog.";

fn check_fixture() -> (tempfile::TempDir, ContextDb, Job) {
    let (dir, db, job) = store_with_candidates();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at)
              VALUES (42, 'project', 'project', 'swe:constraints', 'CONSTRAINTS', ?1, 'old', 1, 1, 1, 1)",
            [format!("Releases need one reviewer.\n{KEPT}")],
        ).unwrap();
        conn.execute(
            "INSERT INTO memory_fact_blocks(publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
             VALUES (?1, 'head', 1, 1, 'user', ?2, ?3)",
            params![job.continuation.publication_id, json!([EVIDENCE]).to_string(), EVIDENCE],
        ).unwrap();
        conn.execute_batch(
            "INSERT INTO memory_fact_block_links(fact_id, block_id) VALUES (2, 1);
             UPDATE memory_pending_facts SET anchor_known = 1, category = 'CONSTRAINTS' WHERE id = 2;",
        ).unwrap();
    });
    (dir, db, job)
}

fn check_stage_reply(fact_one: bool) -> RunResult {
    let mut decisions = vec![];
    if fact_one {
        decisions.push(json!({"fact_id": 1, "action": "new", "check": "new fact"}));
    }
    decisions.push(
        json!({"fact_id": 2, "action": "edit", "check": "remove an outdated rule", "target_id": 42,
        "revision": 1, "removed": [{"memory_id": 42, "clause": 1, "block": 1, "excerpt": EVIDENCE}],
        "kept": [{"memory_id": 42, "clause": 2}], "final_text": KEPT}),
    );
    completed(json!({"result":{"step":"turn_two","decisions":decisions}}).to_string())
}

/// A saved reply's decisions and classification scores are not applied at
/// startup, even when they require no further runner call. Its live chat
/// applies them, and checks again what they were decided on.
#[tokio::test]
async fn a_mixed_reply_saved_before_a_restart_is_applied_by_its_live_chat() {
    for source_moved in [false, true] {
        mixed_reply_saved_before_a_restart(source_moved).await;
    }
}

async fn mixed_reply_saved_before_a_restart(source_moved: bool) {
    let (_dir, db, job) = check_fixture();
    db.with_connection(|conn| {
        conn.execute_batch(
            "UPDATE memory_fact_block_links SET fact_id = 1;
             UPDATE memory_pending_facts SET anchor_known = (id = 1);
             INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                 importance, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (43, 'project', 'project', 'swe:constraints', 'CONSTRAINTS', 'Score this memory.', 'score', 25, 1, 1, 1, 1);
             INSERT INTO memory_classification_items(enqueue_sequence, project_path, memory_id, saved_revision,
                 source_session_id, tool_call_part_id, save_ordinal, excerpt)
             VALUES (1, 'project', 43, 1, 'head', 'part', 1, 'Score this memory.');",
        )
    })
    .unwrap();
    let carrier = Carrier::of(&job);
    let saved = prepare(
        &db,
        &job,
        &carrier,
        &turn_facts(&db, &job).unwrap(),
        None,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let reply = run::Reply {
        text: json!({"result":{"step":"turn_two","decisions":[
            {"fact_id": 1, "action": "edit", "check": "remove an outdated rule", "target_id": 42,
                "revision": 1, "removed": [{"memory_id": 42, "clause": 1, "block": 1, "excerpt": EVIDENCE}],
                "kept": [{"memory_id": 42, "clause": 2}], "final_text": KEPT},
            {"fact_id": 2, "action": "new", "check": "new fact"},
         ], "scores":[{"item":1,"importance":71,"class":"durable"}]}}).to_string(),
        length_capped: false,
        steps: None,
    };
    db.with_connection(|conn| record_reply(conn, &saved.stage, &carrier, &reply))
        .unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityProcess', 'an earlier process') WHERE stage_key = ?1",
            params![saved.stage],
        )
    })
    .unwrap();
    let scores = || {
        db.with_connection(|conn| {
        conn.query_row("SELECT i.state, i.importance, m.importance FROM memory_classification_items i JOIN memories m ON m.id=i.memory_id",
            [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, i64>(2)?)))
    }).unwrap()
    };
    assert_eq!(scores(), ("pending".into(), None, 25));
    let restarted = super::super::restart_tests::restart(&db);
    let held = Some(saved.stage.clone());
    assert_eq!(
        ledger(&db),
        (
            vec![("in_flight".into(), 0, held); 2],
            vec!["replied".into()],
        )
    );
    assert_eq!(scores(), ("pending".into(), None, 25));
    assert!(restarted.runner_client().sends.lock().unwrap().is_empty());
    assert!(restarted.runner_client().reads.lock().unwrap().is_empty());

    if source_moved {
        db.with_connection(|conn| {
            conn.execute("UPDATE memories SET revision = 2 WHERE id = 42", [])
        })
        .unwrap();
    }
    // The edit is checked by a model before it is applied, unless the memory
    // changed since the reply was made: then the decision is stale.
    let client = Client::new(vec![active()], check_verdicts());
    assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
    assert_eq!(
        client.sends.lock().unwrap().len(),
        if source_moved { 0 } else { 2 }
    );
    let edited = if source_moved {
        ("retryable".into(), 1, None)
    } else {
        ("applied".into(), 0, None)
    };
    assert_eq!(
        ledger(&db),
        (
            vec![edited, ("applied".into(), 0, None)],
            vec!["resolved".into()],
        )
    );
    if source_moved {
        assert_eq!(fact_reason(&db, 1).as_deref(), Some("cas_loss"));
    }
    assert_eq!(scores(), ("scored".into(), Some(71), 71));
}

/// The verdicts that let the edit of [`check_stage_reply`] pass: the removed
/// clause is disproved, the kept one is not.
fn check_verdicts() -> Vec<RunResult> {
    vec![
        completed(r#"{"verdicts":[{"id":"[42,1,1]","verdict":"yes"}]}"#),
        completed(r#"{"verdicts":[{"id":"[42,1,2]","verdict":"no"}]}"#),
    ]
}

/// A restart while a fact waits for the model of its check is no doing of the
/// fact: it costs nothing, and the live chat finds the same check again
/// instead of paying for another one.
#[tokio::test(start_paused = true)]
async fn a_restart_during_a_check_is_free_and_the_check_is_found_again() {
    let (_dir, db, job) = check_fixture();
    let mut before = Client::new(vec![active()], vec![check_stage_reply(true)]);
    before.lose_ack_at = Some(2);
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TEMP TABLE at_check(facts TEXT);
             CREATE TEMP TRIGGER see_wait AFTER UPDATE OF request_json ON memory_stage_attempts
             WHEN EXISTS (SELECT 1 FROM memory_check_attempts WHERE state = 'in_flight')
             BEGIN INSERT INTO at_check VALUES (json_extract(NEW.request_json, '$.factsInWork')); END;",
        )
    })
    .unwrap();
    assert_eq!(run(&before, &db, &job).await, Outcome::InFlight);
    let first: Option<String> = db
        .with_connection(|conn| {
            conn.query_row("SELECT facts FROM at_check LIMIT 1", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(first, None, "no fact is in work while its check is out");
    let stage = db
        .with_connection(|conn| {
            conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityProcess', 'an earlier process')",
                [],
            )?;
            conn.query_row("SELECT stage_key FROM memory_stage_attempts", [], |row| {
                row.get::<_, String>(0)
            })
        })
        .unwrap();
    super::super::restart_tests::restart(&db);
    assert_eq!(
        ledger(&db),
        (
            vec![
                ("applied".into(), 0, None),
                ("in_flight".into(), 0, Some(stage))
            ],
            vec!["replied".into()],
        )
    );

    // From a check's answer on, a restart is the fact's doing again.
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TEMP TABLE at_answer(named INTEGER);
             CREATE TEMP TRIGGER see_answer AFTER UPDATE OF state ON memory_check_attempts
             WHEN OLD.state = 'in_flight' AND NEW.state <> 'in_flight'
             BEGIN INSERT INTO at_answer
                 SELECT json_array_length(request_json, '$.factsInWork') FROM memory_stage_attempts; END;",
        )
    })
    .unwrap();
    let after = Client::new(vec![active()], check_verdicts());
    assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
    let named: Vec<Option<i64>> = db
        .with_connection(|conn| {
            conn.prepare("SELECT named FROM at_answer")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap();
    assert_eq!(
        named,
        [Some(1), Some(1)],
        "one fact for each answered check"
    );
    let (sent, found) = (before.sends.lock().unwrap(), after.sends.lock().unwrap());
    assert_eq!(found.len(), 2, "the open check and the next one");
    assert_eq!(found[0].0, sent[1].0);
    assert_eq!(found[0].1.send_id, sent[1].1.send_id);
    assert_eq!(
        ledger(&db),
        (
            vec![("applied".into(), 0, None); 2],
            vec!["resolved".into()],
        )
    );
}

#[tokio::test(start_paused = true)]
async fn stop_session_memory_failure_read_from_runner_keeps_its_reason_and_warning() {
    for stop in [false, true] {
        let (_dir, db, job) = check_fixture();
        let mut runner = Client::new(vec![active()], vec![check_stage_reply(true)]);
        runner.terminal_error_at = Some(2);
        runner.terminal_error_after_status = stop;
        let (db, runner, sessions) = (
            Arc::new(db),
            Arc::new(runner),
            Arc::new(Sessions::default()),
        );
        let capture = crate::test_log::capture();
        let mut work = tokio::spawn({
            let (db, runner, sessions, job) =
                (db.clone(), runner.clone(), sessions.clone(), job.clone());
            async move { run_tracked(runner.as_ref(), &db, &job, sessions).await }
        });
        if stop {
            waiting_for(&runner, 2, &mut work).await;
            let reply = sessions
                .stop(job.owner.clone(), "stop-failing-check".into())
                .await;
            assert_eq!(reply.items.len(), 1);
            assert_eq!(reply.items[0].outcome, "already_finished");
            assert_eq!(reply.items[0].id.as_deref(), Some("run"));
        }
        assert_eq!(work.await.unwrap(), Outcome::Resolved);
        assert_eq!(fact_reason(&db, 2).as_deref(), Some("check_transport"));
        assert_eq!(ledger(&db).0[1], ("retryable".into(), 1, None));
        assert!(runner.cancels.lock().unwrap().is_empty());
        let log = capture.text();
        assert!(
            log.lines().any(
                |line| line.contains("ck-mc: turn two: check failed to send")
                    && line.contains("the child failed on its own")
            ),
            "{log}"
        );
    }
}

fn passing_checks() -> Client {
    Client::new(
        vec![active()],
        vec![
            check_stage_reply(false),
            completed(r#"{"verdicts":[{"id":"[42,1,1]","verdict":"yes"}]}"#),
            completed(r#"{"verdicts":[{"id":"[42,1,2]","verdict":"no"}]}"#),
        ],
    )
}

fn assert_check_charged_at_deadline(db: &ContextDb) {
    assert_eq!(
        ledger(db),
        (
            vec![("applied".into(), 0, None), ("retryable".into(), 1, None)],
            vec!["resolved".into()]
        )
    );
    db.with_connection(|conn| {
        let state: String =
            conn.query_row("SELECT state FROM memory_check_attempts", [], |row| {
                row.get(0)
            })?;
        assert_eq!(state, "transport_failed");
        Ok::<(), rusqlite::Error>(())
    })
    .unwrap();
}

fn assert_check_retried_once(before: &Client, after: &Client, db: &ContextDb) {
    let sends = after.sends.lock().unwrap();
    assert_eq!(sends.len(), 3, "a fresh second turn and its two checks");
    assert_ne!(
        before.sends.lock().unwrap()[1].1.send_id,
        sends[1].1.send_id
    );
    assert_eq!(
        ledger(db).0,
        [("applied".into(), 0, None), ("applied".into(), 1, None)]
    );
    db.with_connection(|conn| {
        let memory: (String, i64) = conn.query_row("SELECT content, revision FROM memories WHERE id = 42", [], |row| Ok((row.get(0)?, row.get(1)?)))?;
        assert_eq!(memory, (KEPT.into(), 2));
        let applied = conn.query_row("SELECT COUNT(*) FROM memory_decision_receipts WHERE json_extract(receipt_json, '$.state') = 'applied'", [], |row| row.get::<_, i64>(0))?;
        assert_eq!(applied, 2);
        Ok::<(), rusqlite::Error>(())
    }).unwrap();
}

#[tokio::test(start_paused = true)]
async fn stop_session_fact_check_retries_like_deadline_without_reapplying_the_first_fact() {
    let (_base_dir, base, base_job) = check_fixture();
    let deadline = cancellable(vec![check_stage_reply(true), active_run()]);
    assert_eq!(
        run(deadline.as_ref(), &base, &base_job).await,
        Outcome::Resolved
    );
    assert_eq!(*deadline.cancels.lock().unwrap(), ["run"]);
    assert_check_charged_at_deadline(&base);
    assert_eq!(fact_reason(&base, 2).as_deref(), Some("check_transport"));

    let (_dir, db, original) = check_fixture();
    let db = Arc::new(db);
    let sessions = Arc::new(Sessions::default());
    let check = cancellable(vec![check_stage_reply(true), active_run()]);
    let mut worker = tokio::spawn({
        let (check, db, original, sessions) = (
            check.clone(),
            db.clone(),
            original.clone(),
            sessions.clone(),
        );
        async move { run_tracked(check.as_ref(), &db, &original, sessions).await }
    });
    waiting_for(&check, 2, &mut worker).await;
    assert_eq!(ledger(&db).0[0], ("applied".into(), 0, None));
    let reply = sessions
        .stop(original.owner.clone(), "stop-check".into())
        .await;
    assert_eq!(reply.items.len(), 1, "the check belongs to its one stage");
    assert_eq!(reply.items[0].kind, "memory_step");
    assert_eq!(reply.items[0].outcome, "stopped");
    assert_eq!(worker.await.unwrap(), Outcome::Resolved);
    assert_eq!(*check.cancels.lock().unwrap(), ["run"]);
    assert_eq!(
        check.sends.lock().unwrap().len(),
        2,
        "no next check in the stopped stage"
    );
    assert_check_charged_at_deadline(&db);
    assert_eq!(fact_reason(&db, 2).as_deref(), Some("stopped"));

    let baseline_next = passing_checks();
    assert_eq!(
        run(&baseline_next, &base, &base_job).await,
        Outcome::Resolved
    );
    assert_check_retried_once(&deadline, &baseline_next, &base);

    let other = other_publication(&db, &original);
    let next = passing_checks();
    assert_eq!(
        run_tracked(&next, &db, &other, sessions.clone()).await,
        Outcome::NothingToSend
    );
    tokio::time::advance(Duration::from_secs(300)).await;
    assert_eq!(
        run_tracked(&next, &db, &other, sessions.clone()).await,
        Outcome::Resolved
    );
    assert_check_retried_once(&check, &next, &db);
    assert_eq!(
        run_tracked(&next, &db, &original, sessions).await,
        Outcome::NothingToSend
    );
}

#[tokio::test(start_paused = true)]
async fn stop_session_stopped_memory_send_uses_the_same_last_attempt_limit() {
    let (_dir, db, job) = store_with_candidates();
    let db = Arc::new(db);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_pending_facts SET fact_attempts = ?1",
            [MAX_STAGE2_ATTEMPTS - 1],
        )
    })
    .unwrap();
    let (runner, sessions) = (
        cancellable(vec![active_run()]),
        Arc::new(Sessions::default()),
    );
    let mut work = tokio::spawn({
        let (db, runner, sessions, job) =
            (db.clone(), runner.clone(), sessions.clone(), job.clone());
        async move { run_tracked(runner.as_ref(), &db, &job, sessions).await }
    });
    waiting_for(&runner, 1, &mut work).await;
    assert_eq!(
        sessions
            .stop(job.owner.clone(), "stop-final-attempt".into())
            .await
            .items[0]
            .outcome,
        "stopped"
    );
    assert_eq!(work.await.unwrap(), Outcome::Stopped);
    assert_eq!(
        ledger(&db),
        (
            vec![("decided_pending".into(), MAX_STAGE2_ATTEMPTS, None); 2],
            vec!["transport_failed".into()]
        )
    );
    for id in [1, 2] {
        assert_eq!(fact_reason(&db, id).as_deref(), Some("stopped"));
    }
    assert_eq!(
        run(runner.as_ref(), &db, &job).await,
        Outcome::NothingToSend
    );
    assert_eq!(runner.sends.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn stop_session_resolver_leaves_later_facts_reserved_after_cancelling_a_check() {
    let (_dir, db, job) = check_fixture();
    db.with_connection(|conn| {
        conn.execute_batch(
            "UPDATE memory_fact_block_links SET fact_id = 1;
         UPDATE memory_pending_facts SET anchor_known = (id = 1);",
        )
    })
    .unwrap();
    let decisions = json!([
        {"fact_id": 1, "action": "edit", "check": "remove an outdated rule", "target_id": 42,
         "revision": 1, "removed": [{"memory_id": 42, "clause": 1, "block": 1, "excerpt": EVIDENCE}],
         "kept": [{"memory_id": 42, "clause": 2}], "final_text": KEPT},
        {"fact_id": 2, "action": "new", "check": "new fact"},
    ]);
    let results = vec![
        completed(json!({"result":{"step":"turn_two","decisions":decisions}}).to_string()),
        active_run(),
    ];
    let (db, runner, sessions) = (
        Arc::new(db),
        cancellable(results),
        Arc::new(Sessions::default()),
    );
    let key = job.owner.clone();
    let mut task = tokio::spawn({
        let (db, runner, sessions) = (db.clone(), runner.clone(), sessions.clone());
        async move { run_tracked(runner.as_ref(), &db, &job, sessions).await }
    });
    waiting_for(&runner, 2, &mut task).await;
    let answer = sessions.stop(key, "stop-first-check".into()).await;
    assert_eq!(answer.items[0].outcome, "stopped");
    assert_eq!(task.await.unwrap(), Outcome::InFlight);
    let stage = runner.sends.lock().unwrap()[0].1.send_id.clone();
    assert_eq!(
        ledger(&db),
        (
            vec![
                ("retryable".into(), 1, None),
                ("in_flight".into(), 0, Some(stage))
            ],
            vec!["replied".into()]
        )
    );
}
