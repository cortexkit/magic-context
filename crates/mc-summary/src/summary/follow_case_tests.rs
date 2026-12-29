use super::*;

#[test]
fn an_older_cut_off_send_is_closed_without_holding_a_chat_with_a_newer_publication() {
    let (_dir, db) = store();
    let session = job().session;
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
               stage, session_id, harness, carrier, state, request_json, started_at) VALUES
               ('cutoff', 'old-project', 'p1', 1, 'turn_one', ?1, ?2, ?3, 'sending', '{\"newestAtSend\":6}', 1),
               ('published', 'new-project', 'p2', 1, 'turn_one', ?1, ?2, ?3, 'published', '{}', 2)",
            rusqlite::params![session.session, session.harness, format!("ck-mc:{}", session.runner)],
        )
    }).unwrap();

    read_at_start(&db);

    assert!(
        payer_gate(&db, &session).is_none(),
        "the older send must not hold the chat"
    );
    assert_eq!(states_of(&db), ["superseded", "published"]);
    assert_eq!(
        records(&db)[0].2["payerGate"]["newest"],
        serde_json::json!(6)
    );
}

#[test]
fn a_late_undo_write_cannot_raise_the_saved_lost_boundary() {
    let (_dir, db) = store();
    let lost = |newest| Gate::Lost {
        newest,
        by_person: false,
    };
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
               stage, session_id, harness, carrier, state, request_json, started_at)
               VALUES ('lost', 'p', 'p1', 1, 'turn_one', 'chat', 'pi', 'ck-mc:runner', 'superseded', ?1, 1)",
            [serde_json::json!({"payerGate": lost(9)}).to_string()],
        )?;
        turn_one::lower_lost(conn, "lost", &lost(3), 3)?;
        turn_one::lower_lost(conn, "lost", &lost(6), 6)
    }).unwrap();

    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(records(&db)[0].2["payerGate"], serde_json::json!(lost(3)));
}

#[test]
fn a_failed_startup_write_keeps_its_gate_and_does_not_block_other_closes() {
    let (_dir, db) = store();
    let job = job();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
              stage, session_id, harness, carrier, state, request_json, started_at)
             VALUES ('cutoff', 'p', 'p1', 1, 'turn_one', ?1, ?2, ?3, 'sending',
                 '{\"chunkStart\":1,\"chunkEnd\":4,\"newestAtSend\":6}', 1)",
            rusqlite::params![job.session.session, job.session.harness, format!("ck-mc:{}", job.session.runner)],
        )?;
        conn.execute_batch(
            "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
              stage, session_id, harness, carrier, state, request_json, started_at)
             SELECT 'other', project_path, 'p2', 1, stage, 'other', harness, carrier,
                    state, request_json, started_at FROM memory_stage_attempts WHERE stage_key = 'cutoff';"
        )?;
        conn.execute_batch(
            "CREATE TRIGGER reject_lost BEFORE UPDATE OF state ON memory_stage_attempts
             WHEN OLD.stage_key = 'cutoff'
             BEGIN SELECT RAISE(ABORT, 'could not close send'); END;",
        )
    })
    .unwrap();
    read_at_start(&db);
    assert_eq!(states_of(&db), ["sending", "superseded"]);
    assert!(following(&db, &job).is_none());
    assert!(
        payer_gate(&db, &job.session).is_some_and(|gate| gate.blocks(10, 6)),
        "no gate protects the possibly delivered work after the startup write failed"
    );
    let other = SessionRef::new(&job.session.runner, &job.session.harness, "other");
    assert!(payer_gate(&db, &other).is_some_and(|gate| gate.blocks(10, 6)));
    db.with_connection(|conn| conn.execute_batch("DROP TRIGGER reject_lost"))
        .unwrap();
    read_at_start(&db);
    assert_eq!(states_of(&db), ["superseded", "superseded"]);
}

#[tokio::test(start_paused = true)]
async fn lowering_a_lost_gate_keeps_the_memory_boundary_even_if_the_write_fails() {
    let (_dir, db) = store();
    let job = job();
    let runner = Runner::new(End::Completed);
    send_and_stop(&runner, &db, &job).await;
    let sql = |sql: &str| db.with_connection(|conn| conn.execute_batch(sql)).unwrap();
    sql("UPDATE memory_stage_attempts
         SET state = 'sending', request_json = json_set(request_json, '$.newestAtSend', 6)
         WHERE stage = 'turn_one'");
    read_at_start(&db);
    let bound = |newest| {
        Some(Gate::Lost {
            newest,
            by_person: false,
        })
    };
    assert_eq!(payer_gate(&db, &job.session), bound(6));
    let save = lower_lost_gate(&db, &job.session, 3).unwrap();
    assert_eq!(payer_gate(&db, &job.session), bound(2));
    save.await.unwrap();
    read_at_start(&db);
    assert_eq!(payer_gate(&db, &job.session), bound(2));
    assert!(lower_lost_gate(&db, &job.session, 4).is_none());

    sql(
        "CREATE TRIGGER reject_boundary BEFORE UPDATE OF request_json ON memory_stage_attempts
          BEGIN SELECT RAISE(ABORT, 'could not save the boundary'); END;",
    );
    lower_lost_gate(&db, &job.session, 2)
        .unwrap()
        .await
        .unwrap();
    assert_eq!(payer_gate(&db, &job.session), bound(1));
    read_at_start(&db);
    assert_eq!(payer_gate(&db, &job.session), bound(2));
}

#[tokio::test(start_paused = true)]
async fn turn_one_publishes_with_recoverable_reply_framing() {
    for shape in ReplyShape::ALL {
        for follow_after_restart in [false, true] {
            let (_dir, db) = store();
            let mut runner = Runner::new(End::Completed);
            runner.reply_shapes[0] = Some(shape);
            let job = job();
            let request = if follow_after_restart {
                send_and_stop(&runner, &db, &job).await;
                following(&db, &job).unwrap()
            } else {
                job.clone()
            };
            let summarized = run::run(&runner, Some(&db), &request)
                .await
                .unwrap()
                .unwrap_or_else(|| {
                    panic!("{shape:?}, followed={follow_after_restart}: no summary")
                });
            publish(&db, &job, &summarized);
            assert_eq!(states_of(&db), ["published"], "{shape:?}");
            assert_eq!(runner.sends(), 1, "{shape:?} needs no repeat send");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_named_run_is_kept_in_its_send_record_without_chat_text() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    send_and_stop(&runner, &db, &job()).await;
    let records = records(&db);
    assert_eq!(records.len(), 1);
    let (state, child, request) = &records[0];
    assert_eq!(state, "dispatched");
    assert_eq!(request["runId"], RUN);
    assert_eq!(
        child.as_deref(),
        Some(runner.sends.lock().unwrap()[0].0.as_str())
    );
    for field in [
        "chunkTokens",
        "hasMore",
        "routeKey",
        "childHarness",
        "contextWindow",
        "outputTokens",
        "systemTokens",
        "promptTokens",
        "sourceDigest",
        "until",
        "sendDigest",
        "moduleRun",
    ] {
        assert!(request.get(field).is_some(), "{field}: {request}");
    }
    assert!(
        !request.to_string().contains("about the build"),
        "the record holds no chat text: {request}"
    );
}

#[tokio::test(start_paused = true)]
async fn workspace_head_follow_requires_the_first_turns_agent_marker() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let agent = "workspace-head";
    let scope = crate::memory_levels::agent_staging_key(agent);
    db.with_connection(|conn| {
        conn.execute("UPDATE memory_publications SET project_path = ?1", [&scope])?;
        conn.execute(
            "UPDATE memory_stage_attempts SET project_path = ?1, stage_key = json_set(stage_key,'$[0]',?1)",
            [&scope],
        )
    }).unwrap();
    read_at_start(&db);
    let follow = follow_of(&db, &job, job.from, None, pack().as_deref()).unwrap();
    assert!(!follow.matches_memory_scope(&scope, Some(agent)));
    drop(follow);
    db.with_connection(|conn| conn.execute(
        "UPDATE memory_stage_attempts SET request_json = json_set(request_json,'$.agentMemoryOwner',?1)",
        [agent],
    )).unwrap();
    read_at_start(&db);
    let follow = follow_of(&db, &job, job.from, None, pack().as_deref()).unwrap();
    assert!(follow.matches_memory_scope(&scope, Some(agent)));
    assert!(!follow.matches_memory_scope(&scope, Some("another-agent")));
}

#[tokio::test(start_paused = true)]
async fn a_new_process_follows_the_run_and_publishes_it_without_sending() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    // The first read the new process makes still finds the run active.
    *runner.active_reads.lock().unwrap() = Some(1);
    let log = crate::test_log::capture();
    let request = following(&db, &job).expect("the record is followed");
    let summarized = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the run's answer");
    assert_eq!(runner.sends(), 1, "nothing is sent again");
    assert_eq!(
        *runner.selects.lock().unwrap(),
        1,
        "no route is picked again"
    );
    let child = runner.sends.lock().unwrap()[0].0.clone();
    assert_eq!(
        runner.reports(),
        [(Outcome::Completed, Some(format!("{child}:turn1")))],
        "the run's usage is counted once, under the id the lost pass would have used"
    );
    let publication = summarized.publication.as_ref().unwrap();
    let (_, _, recorded) = &records(&db)[0];
    assert_eq!(publication.send.chunk, (1, 4));
    assert_eq!(recorded["chunkEnd"], 4);
    let continuation = summarized.continuation.as_ref().expect("a second turn");
    assert_eq!(continuation.child.session.session, child);
    assert_eq!(continuation.publication_id, publication.send.publication_id);
    assert_eq!(states_of(&db), ["dispatched"]);
    let text = log.text();
    assert!(
        text.contains("following a first turn sent before a restart")
            && text.contains("run_state=active"),
        "{text}"
    );
    assert!(
        text.contains("outcome=validated") && text.contains("reason=answered"),
        "{text}"
    );
    assert!(
        !text.contains("published a first turn followed after a restart"),
        "nothing is published before it is stored: {text}"
    );
    publish(&db, &job, &summarized);
    assert_eq!(states_of(&db), ["published"]);
    assert!(
        log.text()
            .contains("published a first turn followed after a restart"),
        "the publication is logged where it is stored"
    );
}

#[tokio::test(start_paused = true)]
async fn a_run_still_active_is_waited_for_then_published() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let reads = *runner.reads.lock().unwrap();
    *runner.active_reads.lock().unwrap() = Some(3);
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(summarized.is_some());
    assert_eq!(runner.sends(), 1);
    assert!(*runner.reads.lock().unwrap() >= reads + 4);
}

#[tokio::test(start_paused = true)]
async fn persistent_reasoning_samples_tests_sleeping_clock_run_is_followed_as_active() {
    use crate::summary::persistent_reasoning_corpus::{corpus, reply};

    let Some(dir) = corpus("1.2") else { return };
    let status: RunStatus = reply(&dir, "chatgpt_sleeping.run_status.json");
    assert_eq!(status.state, states::ACTIVE);
    assert!(status.error.is_none());
    assert!(status.awaits.is_none());

    let (_temp, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let reads_before = *runner.reads.lock().unwrap();
    *runner.active_reads.lock().unwrap() = Some(1);
    *runner.status_sample.lock().unwrap() = Some(status);
    let log = crate::test_log::capture();
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(
        summarized.is_some(),
        "the sleeping run must be followed to completion"
    );
    assert!(runner.status_sample.lock().unwrap().is_none());
    assert!(log.text().contains("run_state=active"), "{}", log.text());
    assert_eq!(*runner.reads.lock().unwrap() - reads_before, 2);
    assert_eq!(runner.sends(), 1);
    assert!(runner.cancels.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_failed_run_is_given_up_unreported_and_sent_again_by_the_next_pass() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let log = crate::test_log::capture();
    // Nothing for the session to handle: the ordinary path decides.
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(log.text().contains("reason=run_not_completed"));
    assert_eq!(runner.sends(), 1);
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(following(&db, &job).is_none());
    *runner.end.lock().unwrap() = End::Completed;
    let next = run::run(&runner, Some(&db), &job).await.unwrap();
    assert!(next.is_some());
    assert_eq!(runner.sends(), 2, "the next pass sends the chunk again");
}

#[tokio::test(start_paused = true)]
async fn a_child_or_run_the_runner_no_longer_knows_is_given_up_unread() {
    for code in ["unknown_session", "unknown_run"] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        let reads = *runner.reads.lock().unwrap();
        *runner.status_refusal.lock().unwrap() = Some(code);
        let request = following(&db, &job).unwrap();
        assert!(run::run(&runner, Some(&db), &request)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            *runner.reads.lock().unwrap(),
            reads,
            "{code}: no result read"
        );
        assert!(runner.reports().is_empty(), "{code}");
        assert_eq!(states_of(&db), ["superseded"], "{code}");
        assert!(payer_gate(&db, &job.session)
            .expect("an unknown chat or run is lost")
            .blocks(run::now_ms(), job.newest_at_send));
    }
}

/// Messages that changed since the send, in their words or only in their
/// ids, give the record up before the prompt is compared.
#[tokio::test(start_paused = true)]
async fn a_chunk_whose_messages_changed_is_given_up() {
    for change in ["words", "ids"] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        let mut changed = entries("about the build");
        if change == "words" {
            changed = entries("about the release");
        } else {
            changed[1].mid = "another message".into();
        }
        runner.set_entries(&changed);
        let log = crate::test_log::capture();
        let request = following(&db, &job).unwrap();
        assert!(
            run::run(&runner, Some(&db), &request)
                .await
                .unwrap()
                .is_none(),
            "{change}"
        );
        assert_eq!(states_of(&db), ["superseded"], "{change}");
        assert!(runner.reports().is_empty(), "{change}");
        assert!(log.text().contains("reason=chunk_changed"), "{change}");
        assert!(payer_gate(&db, &job.session).is_none(), "{change}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_unusable_reply_is_given_up_unreported() {
    for (end, reason, lost) in [
        (End::Invalid, "reason=reply_invalid", false),
        (End::Empty, "reason=reply_empty", false),
        (End::Missing, "reason=unread", true),
    ] {
        let (_dir, db) = store();
        let runner = Runner::new(end);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        let request = following(&db, &job).unwrap();
        let log = crate::test_log::capture();
        assert!(run::run(&runner, Some(&db), &request)
            .await
            .unwrap()
            .is_none());
        assert!(log.text().contains(reason), "{}", log.text());
        assert_eq!(states_of(&db), ["superseded"]);
        assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
        assert_eq!(
            payer_gate(&db, &job.session),
            lost.then_some(Gate::Lost {
                newest: job.newest_at_send,
                by_person: false,
            }),
            "{end:?}"
        );
    }
}

#[test]
fn every_follow_give_up_reason_classifies_whether_it_lost_the_answer() {
    // Generate the cases and an exhaustive match from the same list, so adding
    // a reason requires both a classification and a case that checks it.
    macro_rules! reasons {
        ($($variant:ident $([$pattern:pat, $value:expr])? => $lost:expr),+ $(,)?) => {{
            fn expected(reason: Why) -> bool {
                match reason { $(Why::$variant $(($pattern))? => $lost),+ }
            }
            for reason in [$(Why::$variant $(($value))?),+] {
                assert_eq!(reason.gate(42, true), expected(reason).then_some(Gate::Lost {
                    newest: 42, by_person: true,
                }), "{}", reason.label());
            }
        }};
    }

    reasons! {
        ChildUnknown => true,
        RunUnknown => true,
        Unread => true,
        RetryRun => true,
        TooManyVisits => true,
        TooOld => true,
        RecordIncomplete => true,
        ChunkMoved => false,
        ChunkChanged => false,
        PromptsChanged => false,
        PromptsUnavailable => true,
        PublicationAuthorityChanged => false,
        MemoryChanged => false,
        RunNotCompleted => false,
        ReplyCutOff => false,
        ReplyEmpty => false,
        ReplyInvalid => false,
        PlacementChanged => false,
        Hold[_, "known_hold"] => false,
    }
}

#[tokio::test(start_paused = true)]
async fn a_record_of_another_memory_pack_is_left_as_it_is() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    assert!(inherited(
        &db,
        &job.session,
        job.from,
        None,
        Some("another:pack"),
        None,
        &crate::stop_session::Sessions::default(),
    )
    .is_none());
    // Not given up either: the record is left as it is.
    let (state, _, request) = &records(&db)[0];
    assert_eq!(state, "dispatched");
    assert!(request.get("recoveryVisits").is_none(), "no visit counted");
}

#[tokio::test(start_paused = true)]
async fn a_record_past_three_visits_or_a_day_is_given_up() {
    for (column, value) in [
        (
            "request_json",
            "json_set(request_json, '$.recoveryVisits', 3)",
        ),
        ("started_at", "started_at - 86400000"),
    ] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        db.with_connection(|conn| {
            conn.execute(
                &format!("UPDATE memory_stage_attempts SET {column} = {value}"),
                [],
            )
        })
        .unwrap();
        assert!(following(&db, &job).is_none(), "{column}");
        assert_eq!(states_of(&db), ["superseded"], "{column}");
        assert!(payer_gate(&db, &job.session)
            .expect("an unread answer past its recovery limit is lost")
            .blocks(run::now_ms(), job.newest_at_send));
    }
}

#[tokio::test(start_paused = true)]
async fn each_follow_counts_a_visit() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    for visit in 1..=3 {
        // Each visit is a new process's.
        read_at_start(&db);
        drop(following(&db, &job).unwrap());
        assert_eq!(records(&db)[0].2["recoveryVisits"], visit);
    }
    read_at_start(&db);
    assert!(following(&db, &job).is_none());
    assert_eq!(states_of(&db), ["superseded"]);
}

#[tokio::test(start_paused = true)]
async fn a_record_still_sending_is_closed_without_following_and_waits_for_new_history() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let mut job = job();
    send_and_stop(&runner, &db, &job).await;
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET state = 'sending', request_json = json_remove(request_json, '$.runId')",
            [],
        )
    })
    .unwrap();
    read_at_start(&db);
    assert!(following(&db, &job).is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    let gate = payer_gate(&db, &job.session).expect("the unnamed run might have been sent");
    assert!(gate.blocks(run::now_ms(), job.newest_at_send));
    job.newest_at_send += 1;
    assert!(!gate.blocks(run::now_ms(), job.newest_at_send));
    assert!(run::run(&runner, Some(&db), &job).await.unwrap().is_some());
    assert_eq!(runner.sends(), 2);
    assert_eq!(states_of(&db), ["superseded", "dispatched"]);
}

#[tokio::test(start_paused = true)]
async fn a_send_that_cannot_be_closed_at_the_start_leaves_the_saved_gates_in_force() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let sql = |sql: &str| db.with_connection(|conn| conn.execute_batch(sql)).unwrap();
    sql("UPDATE memory_stage_attempts SET state = 'sending'");
    read_at_start(&db);
    // Another chat's send was cut off since, and now nothing can be written.
    sql(
        "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
             stage, session_id, harness, carrier, state, request_json, started_at)
           SELECT 'another', project_path, publication_id, run_attempt + 1, stage, 'another',
             harness, carrier, 'sending', '{}', started_at FROM memory_stage_attempts;
         CREATE TRIGGER full BEFORE UPDATE ON memory_stage_attempts
           BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    gates().lock().unwrap().remove(&db.path);
    read_at_start(&db);
    assert!(payer_gate(&db, &job.session)
        .expect("the gate that was saved before")
        .blocks(run::now_ms(), job.newest_at_send));
}

#[tokio::test(start_paused = true)]
async fn a_legacy_sending_record_uses_until_then_chunk_end_as_its_lost_watermark() {
    for (until, newest) in [(Some(70), 70), (None, 42)] {
        let (_dir, db) = store();
        let job = job();
        send_and_stop(&Runner::new(End::Completed), &db, &job).await;
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memory_stage_attempts SET state = 'sending',
                request_json = json_set(json_remove(request_json, '$.runId', '$.newestAtSend'),
                                        '$.until', ?1, '$.chunkEnd', 42)",
                [until],
            )
        })
        .unwrap();
        read_at_start(&db);
        assert_eq!(
            payer_gate(&db, &job.session),
            Some(Gate::Lost {
                newest,
                by_person: false
            })
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_gate_blocks_an_older_open_run_of_the_same_chat_in_another_project() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let earlier = job();
    send_and_stop(&runner, &db, &earlier).await;
    let mut later = earlier.clone();
    later.project = Some("other-project".into());
    *runner.send_transport.lock().unwrap() = Some(Arc::new(|_, _| {
        Box::pin(async {
            Err(ClientError::refused(
                crate::client::OUTCOME_UNKNOWN,
                "the answer was lost",
            ))
        })
    }));
    assert!(matches!(
        run::run(&runner, Some(&db), &later).await,
        Err(SummaryError::OutcomeUnknown(_))
    ));
    as_earlier_process(&db);
    assert_eq!(states_of(&db), ["dispatched", "superseded"]);
    assert!(following(&db, &earlier).is_none());
    assert_eq!(states_of(&db), ["dispatched", "superseded"]);
}

#[tokio::test(start_paused = true)]
async fn an_ordinary_timeout_does_not_save_a_lost_answer_gate() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.active_reads.lock().unwrap() = None;
    let job = job();
    let error = run::run(&runner, Some(&db), &job).await.unwrap_err();
    assert_eq!(error, SummaryError::Failed(run::TIMED_OUT.into()));
    assert!(!runner.cancels.lock().unwrap().is_empty());
    assert!(payer_gate(&db, &job.session).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_record_this_process_is_following_is_not_followed_twice() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let first = following(&db, &job).unwrap();
    // Listed again, as for a Setup that read the list before the first
    // follow took the chat off it: only the claim keeps the two apart.
    read_at_start(&db);
    assert!(following(&db, &job).is_none());
    assert_eq!(records(&db)[0].0, "dispatched");
    drop(first);
    read_at_start(&db);
    assert!(following(&db, &job).is_some());
}

#[tokio::test(start_paused = true)]
async fn a_run_this_process_sent_and_could_not_use_is_not_followed_later() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    assert!(run::run(&runner, Some(&db), &job).await.is_err());
    let states = states_of(&db);
    assert!(
        !states.is_empty() && states.iter().all(|state| state == "superseded"),
        "{states:?}"
    );
    as_earlier_process(&db);
    assert!(following(&db, &job).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_record_this_process_sent_is_not_followed() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    start_and_stop(&runner, &db, &job).await;
    // Listed, as a record of this process could be if it were read at start.
    read_at_start(&db);
    assert!(following(&db, &job).is_none());
    assert_eq!(states_of(&db), ["dispatched"]);
}

#[tokio::test(start_paused = true)]
async fn a_chunk_the_session_summarized_or_cut_since_is_given_up() {
    for (from, cut) in [(5, None), (1, Some(1))] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        assert!(follow_of(&db, &job, from, cut, pack().as_deref()).is_none());
        assert_eq!(states_of(&db), ["superseded"], "{from} {cut:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_memory_setting_changed_since_is_given_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let reads = *runner.reads.lock().unwrap();
    let log = crate::test_log::capture();
    let mut request = following(&db, &job).unwrap();
    request.memory_enabled = false;
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    // Given up before the runner is asked about the run.
    assert_eq!(*runner.reads.lock().unwrap(), reads);
    assert!(log.text().contains("reason=memory_changed"));
}

#[tokio::test(start_paused = true)]
async fn a_reply_cut_off_at_its_limit_is_given_up_unreported() {
    let (_dir, db) = store();
    let runner = Runner::new(End::CutOff);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let log = crate::test_log::capture();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(log.text().contains("reason=reply_cut_off"));
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
}

#[tokio::test(start_paused = true)]
async fn a_run_the_runner_reports_unknown_is_given_up_unread() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let reads = *runner.reads.lock().unwrap();
    *runner.status_state.lock().unwrap() = Some("unknown");
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(*runner.reads.lock().unwrap(), reads);
    assert_eq!(states_of(&db), ["superseded"]);
}

#[tokio::test(start_paused = true)]
async fn a_run_still_active_at_the_deadline_is_given_up_unreported() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.active_reads.lock().unwrap() = None;
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
}

#[test]
fn a_retry_child_is_told_from_the_first_one() {
    assert_eq!(retry_of("head:mc-summary:1-4:d:turn-one"), 0);
    assert_eq!(retry_of("head:mc-summary:1-4:d:turn-one:retry2"), 2);
    assert_eq!(
        usage_id("head:mc-summary:1-4:d:turn-one"),
        "head:mc-summary:1-4:d:turn-one:turn1"
    );
}

#[test]
fn a_shape_reads_back_as_written() {
    let shape = Shape {
        chunk_tokens: 9,
        has_more: true,
        emergency: true,
        force_keep_last_compartment: false,
        memory_enabled: true,
        auto_promote: false,
        route_key: "test/model".into(),
        child_harness: "pi".into(),
        context_window: 400_000,
        output_tokens: 32_000,
        service_tier: Some("flex".into()),
        system_tokens: 10,
        prompt_tokens: 20,
        memory_pack: Some("swe".into()),
        memory_pack_digest: None,
        source_digest: "abc".into(),
        until: 12,
        wrapup: true,
        floor_lift: Some(FloorLift {
            mark: Some((4, "m4".into())),
            lifted_before: None,
        }),
        payer: crate::client::Payer::Unnamed,
    };
    let mut request = json!({"lane": "enabled"});
    shape.write(&mut request);
    assert_eq!(Shape::read(&request), Some(shape));
}

/// Each field of two report bodies, nested ones included, is the same.
fn assert_same_report(first: &Value, again: &Value, path: &str) {
    match (first, again) {
        (Value::Object(first), Value::Object(again)) => {
            let keys: BTreeSet<&String> = first.keys().chain(again.keys()).collect();
            for key in keys {
                assert_same_report(
                    first.get(key).unwrap_or(&Value::Null),
                    again.get(key).unwrap_or(&Value::Null),
                    &format!("{path}.{key}"),
                );
            }
        }
        _ => assert_eq!(first, again, "report field {path}"),
    }
}

/// A process that reported a run's success and stopped before the
/// publication was stored: the next process follows the same run and sends
/// the same report, which routing counts once.
#[tokio::test(start_paused = true)]
async fn a_success_reported_before_its_publication_is_counted_once_when_followed() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    let old = run::run(&runner, Some(&db), &job)
        .await
        .unwrap()
        .expect("the old process validated an answer");
    assert_eq!(
        runner.reports().len(),
        1,
        "the old process settled its route"
    );
    assert_eq!(states_of(&db), ["dispatched"]);
    drop(old); // the old process stops before publication
    as_earlier_process(&db);
    let log = crate::test_log::capture();
    let request = following(&db, &job).unwrap();
    let recovered = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the new process reads the same answer");
    assert_eq!(runner.sends(), 1);
    let bodies = runner.bodies("decision-1");
    assert_eq!(bodies.len(), 2, "the follower reports the run too");
    assert_same_report(&bodies[0], &bodies[1], "report");
    assert_eq!(
        runner.reports().len(),
        1,
        "routing counts one report for one run: {:?}",
        runner.reports()
    );
    assert!(
        !log.text().contains("routing refused"),
        "a duplicate is no refusal"
    );
    publish(&db, &job, &recovered);
    assert_eq!(states_of(&db), ["published"]);
}

/// A give-up whose write failed leaves the record open and is not logged as
/// given up; the next process follows the run again and gives it up, and
/// neither process reports it.
#[tokio::test(start_paused = true)]
async fn a_give_up_that_could_not_be_stored_is_tried_again_by_the_next_process() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER reject_supersede BEFORE UPDATE OF state ON memory_stage_attempts
             WHEN OLD.stage='turn_one' AND NEW.state='superseded'
             BEGIN SELECT RAISE(ABORT,'injected supersede failure'); END;",
        )
    })
    .unwrap();
    let log = crate::test_log::capture();
    let first = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &first)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["dispatched"]);
    let text = log.text();
    assert!(
        text.contains("send record could not be updated")
            && text.contains("error_class=constraint")
            && text.contains("reason=run_not_completed")
            && !text.contains("outcome=given_up"),
        "a give-up that was not stored is not logged as given up: {text}"
    );
    drop(first);
    db.with_connection(|conn| conn.execute_batch("DROP TRIGGER reject_supersede"))
        .unwrap();

    read_at_start(&db); // the next process
    let second = following(&db, &job).expect("the failed write left the record open");
    assert!(run::run(&runner, Some(&db), &second)
        .await
        .unwrap()
        .is_none());
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
    assert_eq!(states_of(&db), ["superseded"]);
}
/// A process lost while it follows a run leaves the record open and its
/// claim released; the next process reads and publishes the same run.
#[tokio::test(start_paused = true)]
async fn a_follow_lost_in_flight_is_followed_by_the_next_process() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.active_reads.lock().unwrap() = None;
    let first = following(&db, &job).unwrap();
    tokio::select! {
        biased;
        () = runner.read.notified() => {}
        result = run::run(&runner, Some(&db), &first) => panic!("the follow ended: {result:?}"),
    }
    drop(first);
    assert_eq!(records(&db)[0].2["recoveryVisits"], 1);
    assert_eq!(states_of(&db), ["dispatched"]);

    *runner.active_reads.lock().unwrap() = Some(0);
    read_at_start(&db); // the next process
    let second = following(&db, &job).expect("the next process may follow");
    let recovered = run::run(&runner, Some(&db), &second)
        .await
        .unwrap()
        .expect("the same answer is usable");
    assert_eq!(runner.sends(), 1);
    assert_eq!(records(&db)[0].2["recoveryVisits"], 2);
    assert_eq!(runner.reports().len(), 1);
    publish(&db, &job, &recovered);
    assert_eq!(states_of(&db), ["published"]);
}

/// A stop that lands while the follow first reads the run's state is a
/// stop, as in an ordinary run: the run is asked to stop, the session sees
/// a stop rather than a summarizer failure, and the record stays open.
#[tokio::test(start_paused = true)]
async fn a_stop_before_the_follow_reads_its_run_is_a_stop() {
    let (_dir, db) = store();
    let db = Arc::new(db);
    let runner = Arc::new(Runner::new(End::Completed));
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.active_reads.lock().unwrap() = None;
    let request = following(&db, &job).unwrap();
    let result = stop_during(&runner, &db, request, StopAt::Status).await;
    assert!(
        matches!(result, Err(SummaryError::SessionStopped(_))),
        "an ordinary stopped run ends SessionStopped; the follow ended {result:?}"
    );
    assert_eq!(states_of(&db), ["dispatched"]);
    assert_eq!(runner.sends(), 1);
    assert_eq!(
        *runner.cancels.lock().unwrap(),
        [RUN],
        "the stop reaches the run"
    );
    assert_eq!(
        runner.reports(),
        [(Outcome::Cancelled, None)],
        "reported as an ordinary stopped run is"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stopped_queued_summary_still_saves_the_lost_answer_gate() {
    use crate::stop_session::{Kind, Sessions};

    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    let sessions = Arc::new(Sessions::default());
    *runner.queued_send.lock().unwrap() = true;
    *runner.lost_receipt.lock().unwrap() = true;
    let work = sessions.track(
        &job.session,
        Kind::Summary,
        None,
        run::run(&runner, Some(&db), &job),
    );
    let (result, stop) = tokio::join!(work, async {
        runner.queued.notified().await;
        sessions.stop(job.session.clone(), "stop".into()).await
    });
    assert!(
        matches!(&result, Err(SummaryError::SessionStopped(error)) if matches!(**error, SummaryError::OutcomeUnknown(_))),
        "{result:?}"
    );
    assert_eq!(stop.items.len(), 1);
    assert_eq!(runner.sends(), 1);
    assert_eq!(states_of(&db), ["superseded"]);
    read_at_start(&db);
    assert_eq!(
        payer_gate(&db, &job.session),
        Some(Gate::Lost {
            newest: job.newest_at_send,
            by_person: false
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_followed_result_with_unknown_state_is_lost_after_an_active_status() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Unknown);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.status_sample.lock().unwrap() = Some(RunStatus::new(states::ACTIVE));
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        payer_gate(&db, &job.session),
        Some(Gate::Lost {
            newest: job.newest_at_send,
            by_person: false
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_permanent_refusal_of_a_followed_result_is_lost_without_another_read() {
    for code in [
        "unknown_run",
        "unknown_session",
        crate::client::OUTCOME_UNKNOWN,
    ] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        *runner.status_sample.lock().unwrap() = Some(RunStatus::new(states::ACTIVE));
        *runner.result_refusal.lock().unwrap() = Some(code);
        let request = following(&db, &job).unwrap();
        let before = *runner.result_attempts.lock().unwrap();
        assert!(run::run(&runner, Some(&db), &request)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            *runner.result_attempts.lock().unwrap(),
            before + 1,
            "{code}"
        );
        assert!(runner.cancels.lock().unwrap().is_empty(), "{code}");
        assert_eq!(
            payer_gate(&db, &job.session),
            Some(Gate::Lost {
                newest: job.newest_at_send,
                by_person: false
            }),
            "{code}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_followed_run_is_lost_when_both_reads_stay_unavailable_until_the_deadline() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.status_sample.lock().unwrap() = Some(RunStatus::new(states::ACTIVE));
    *runner.result_refusal.lock().unwrap() = Some("unavailable");
    let before = *runner.result_attempts.lock().unwrap();
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(*runner.result_attempts.lock().unwrap() > before + 1);
    assert_eq!(*runner.cancels.lock().unwrap(), [RUN]);
    assert_eq!(
        payer_gate(&db, &job.session),
        Some(Gate::Lost {
            newest: job.newest_at_send,
            by_person: false
        })
    );
}

/// A followed run that completed with a usable answer, and one the chat's
/// stop ended, are reported as the process that sent the run reports the
/// same end, body for body.
#[tokio::test(start_paused = true)]
async fn a_followed_success_or_stop_is_reported_as_the_process_that_sent_it_reports_it() {
    let table = [
        (Case::Ends(End::Completed), Outcome::Completed),
        (Case::Stopped { cancelled: true }, Outcome::Cancelled),
        (Case::Stopped { cancelled: false }, Outcome::Cancelled),
    ];
    for (case, outcome) in table {
        let job = job();
        // The process that sent the run, to the run's end.
        let (_sent_dir, sent_db) = store();
        let sent_db = Arc::new(sent_db);
        let sent = Arc::new(Runner::new(End::Completed));
        let sent_result = run_to(&sent, &sent_db, job.clone(), case).await;
        // A later process following the same run.
        let (_dir, db) = store();
        let db = Arc::new(db);
        let runner = Arc::new(Runner::new(End::Completed));
        send_and_stop(&runner, &db, &job).await;
        let request = following(&db, &job).unwrap();
        let followed = run_to(&runner, &db, request, case).await;
        let (by_sender, by_follower) = (sent.bodies("decision-1"), runner.bodies("decision-1"));
        assert_eq!(by_sender.len(), 1, "{case:?}: {by_sender:?}");
        assert_eq!(by_follower.len(), 1, "{case:?}: {by_follower:?}");
        assert_eq!(
            by_sender[0]["outcome"],
            serde_json::to_value(&outcome).unwrap(),
            "{case:?}"
        );
        assert_same_report(&by_sender[0], &by_follower[0], &format!("{case:?}"));
        assert_eq!(
            sent_result.is_ok(),
            followed.is_ok(),
            "{case:?}: sent {sent_result:?}, followed {followed:?}"
        );
        if matches!(case, Case::Stopped { .. }) {
            assert!(
                matches!(followed, Err(SummaryError::SessionStopped(_))),
                "{case:?}: {followed:?}"
            );
            assert_eq!(states_of(&db), ["dispatched"], "{case:?}");
        }
    }
}

/// Every end of a followed run but a usable answer gives the run up: the
/// record is superseded, nothing is reported to routing, the session gets
/// nothing to handle, and its next ordinary pass sends the chunk once.
#[tokio::test(start_paused = true)]
async fn every_end_but_a_usable_answer_is_given_up_unreported_and_sent_again_once() {
    for case in GIVE_UP_ENDS {
        let job = job();
        let (_dir, db) = store();
        let db = Arc::new(db);
        let runner = Arc::new(Runner::new(End::Completed));
        send_and_stop(&runner, &db, &job).await;
        let request = following(&db, &job).unwrap();
        let followed = run_to(&runner, &db, request, case).await;
        assert!(
            matches!(followed, Ok(None)),
            "{case:?}: nothing for the session to handle: {followed:?}"
        );
        assert_eq!(states_of(&db), ["superseded"], "{case:?}");
        assert!(runner.bodies("decision-1").is_empty(), "{case:?}");
        assert_eq!(runner.sends(), 1, "{case:?}: the follow sent nothing");
        // The ordinary pass, on a runner that answers.
        *runner.end.lock().unwrap() = End::Completed;
        *runner.later_end.lock().unwrap() = None;
        *runner.active_reads.lock().unwrap() = Some(0);
        runner.usage_by_run.lock().unwrap().clear();
        assert!(
            run::run(runner.as_ref(), Some(db.as_ref()), &job)
                .await
                .unwrap()
                .is_some(),
            "{case:?}"
        );
        assert_eq!(runner.sends(), 2, "{case:?}: the next pass sends once");
    }
}

/// The sending process's first run ended in a transient error the sender
/// would retry, and the process stopped before it sent the retry: the
/// record still names the first run. The sender, had it lived, would have
/// retried and reported both runs completed. The follower reports nothing;
/// the ordinary path sends once and reports its own run.
#[tokio::test(start_paused = true)]
async fn a_first_run_the_sender_would_retry_is_given_up_unreported() {
    let job = job();
    // The uninterrupted sender: two sends, both runs reported completed.
    let (_sent_dir, sent_db) = store();
    let sent = Runner::new(End::RetryNow);
    assert!(run::run(&sent, Some(&sent_db), &job)
        .await
        .unwrap()
        .is_some());
    assert_eq!(sent.sends(), 2);
    let by_sender = sent.bodies("decision-1");
    assert_eq!(by_sender.len(), 2, "{by_sender:?}");
    assert!(
        by_sender
            .iter()
            .all(|body| body["outcome"] == serde_json::to_value(Outcome::Completed).unwrap()),
        "{by_sender:?}"
    );

    // Lost after the first run ended and before its retry was sent.
    let (_dir, db) = store();
    let runner = Runner::new(End::RetryNow);
    send_and_stop(&runner, &db, &job).await;
    assert!(!records(&db)[0].1.as_deref().unwrap().contains(":retry"));
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(
        runner.bodies("decision-1").is_empty(),
        "the follower reports nothing for the run"
    );
    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(runner.sends(), 1);
    *runner.end.lock().unwrap() = End::Completed;
    assert!(run::run(&runner, Some(&db), &job).await.unwrap().is_some());
    assert_eq!(runner.sends(), 2, "the ordinary path sends once");
    assert_eq!(
        runner.reports().len(),
        1,
        "routing counts only the ordinary pass's run"
    );
}
/// A followed first turn's second turn runs in the same child to its end.
#[tokio::test(start_paused = true)]
async fn a_followed_first_turn_runs_its_second_turn_to_its_end() {
    let (_dir, db) = store();
    let runner = Runner::new(End::WithFact);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the run's answer");
    assert_eq!(
        summarized.publication.as_ref().unwrap().candidates.len(),
        1,
        "the answer's fact is a candidate for the second turn"
    );
    publish(&db, &job, &summarized);
    let continuation = summarized.continuation.expect("a second turn");
    let second = turn_two::Job {
        owner: job.session.clone(),
        project: PROJECT.into(),
        project_root: None,
        continuation,
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority: None,
        agent_id: None,
    };
    assert_eq!(
        turn_two::run(&runner, &db, &second).await,
        turn_two::Outcome::Resolved
    );
    let sends = runner.sends.lock().unwrap();
    assert_eq!(
        sends.len(),
        2,
        "the second turn is the only send after the restart"
    );
    assert_eq!(sends[1].0, sends[0].0, "in the first turn's child");
}

#[tokio::test(start_paused = true)]
async fn ordinary_coding_sends_keep_their_prompt_and_request_bytes() {
    use sha2::{Digest, Sha256};

    let (_dir, db) = store();
    let runner = Runner::new(End::WithFact);
    let job = job();
    let summarized = run::run(&runner, Some(&db), &job)
        .await
        .unwrap()
        .expect("an ordinary first-turn summary");
    assert_eq!(summarized.publication.as_ref().unwrap().candidates.len(), 1);
    publish(&db, &job, &summarized);
    let second = turn_two::Job {
        owner: job.session.clone(),
        project: PROJECT.into(),
        project_root: None,
        continuation: summarized.continuation.expect("a second turn"),
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority: None,
        agent_id: None,
    };
    assert_eq!(
        turn_two::run(&runner, &db, &second).await,
        turn_two::Outcome::Resolved
    );

    let sends = runner.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].0, sends[0].0);
    let expected = [
        (
            "d04506845c328388ebe40afb1c5d4ee31a68202b09c70be0e342450769bc3793",
            "dc3dd525c8ed91fd7cd788f5eede6023ed2a787e10cfdcffa10e962b936d7b47",
        ),
        (
            "1467cea63e2197a4c674d9c2bcc7e629f6d64847a258f42f76d722e0d575a969",
            "baf519a64e1fd5a3baebf646ea4d944857724a245b239f177b78a167a5fa04cd",
        ),
    ];
    for (index, ((_, request), (expected_prompt, expected_body))) in
        sends.iter().zip(expected).enumerate()
    {
        let turn = index + 1;
        let prompt = Sha256::digest(request.prompt_text().as_bytes());
        // The second send ID contains the random publication UUID. Compare
        // canonical JSON with only that transport field removed from both sends.
        let mut canonical = serde_json::to_value(request).unwrap();
        assert!(canonical
            .as_object_mut()
            .unwrap()
            .remove("send_id")
            .is_some());
        let body = Sha256::digest(serde_json::to_vec(&canonical).unwrap());
        eprintln!("ordinary-turn-{turn} prompt={prompt:x} request={body:x}");
        assert_eq!(format!("{prompt:x}"), expected_prompt, "turn {turn} prompt");
        assert_eq!(format!("{body:x}"), expected_body, "turn {turn} request");
    }
}

/// A new build or changed settings that would ask another question give the
/// record up unread: its answer is to the old question.
#[tokio::test(start_paused = true)]
async fn an_answer_to_other_prompt_texts_is_given_up() {
    for change in ["build", "language"] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        if change == "build" {
            db.with_connection(|conn| {
                conn.execute(
                    "UPDATE memory_stage_attempts
                     SET request_json = json_set(request_json, '$.sendDigest', 'an older build')",
                    [],
                )
            })
            .unwrap();
        }
        let log = crate::test_log::capture();
        let mut request = following(&db, &job).unwrap();
        if change == "language" {
            request.language = Some("de".into());
        }
        assert!(
            run::run(&runner, Some(&db), &request)
                .await
                .unwrap()
                .is_none(),
            "{change}"
        );
        assert_eq!(states_of(&db), ["superseded"], "{change}");
        assert!(runner.reports().is_empty(), "{change}");
        assert!(log.text().contains("reason=prompts_changed"), "{change}");
    }
}

#[tokio::test(start_paused = true)]
async fn upgrade_does_not_follow_a_turn_one_answer_to_a_prompt_with_an_old_hint() {
    let (_old_dir, old_db) = store();
    let (_dir, db) = store();
    let job = job();
    let runner = Runner::new(End::Completed);
    let hint = "<ctx-search-hint>\nYour memory may contain 1 related fragment:\n- legacyaardvark…\n</ctx-search-hint>";
    let transcript = |separator| {
        let mut entries = entries("about the build");
        entries[0].parts[0].body = PartBody::Text {
            text: format!("message 1 about the build{separator}{hint}").into(),
        };
        entries
    };
    // The unappended control renders the same words the old normalizer
    // sent, without making this test depend on production hint stripping.
    *runner.entries.lock().unwrap() = transcript(" ");
    send_and_stop(&runner, &old_db, &job).await;
    let old = records(&old_db)[0].2["sendDigest"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner = Runner::new(End::Completed);
    *runner.entries.lock().unwrap() = transcript("\n\n");
    send_and_stop(&runner, &db, &job).await;
    assert_ne!(records(&db)[0].2["sendDigest"], old);
    db.with_connection(|conn| conn.execute(
        "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.sendDigest', ?1)", [&old],
    )).unwrap();
    let request = following(&db, &job).unwrap();
    let log = crate::test_log::capture();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(runner.sends(), 1);
    assert!(log.text().contains("reason=prompts_changed"));
    assert!(run::run(&runner, Some(&db), &job).await.unwrap().is_some());
    assert_eq!(runner.sends(), 2);
    assert!(!runner.sends.lock().unwrap()[1]
        .1
        .prompt_text()
        .contains("legacyaardvark"));
}

/// Setup looks its chat up in the list read when the process started: a
/// record that list does not name is not searched for in the store.
#[tokio::test(start_paused = true)]
async fn a_chat_is_looked_up_only_in_the_list_read_at_start() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    read_at_start(&db); // the process starts with nothing open
    start_and_stop(&runner, &db, &job).await;
    by_earlier_process(&db);
    assert!(following(&db, &job).is_none(), "not on the list");
    assert!(
        records(&db)[0].2.get("recoveryVisits").is_none(),
        "the record is not read"
    );
    read_at_start(&db);
    assert!(following(&db, &job).is_some(), "on the next start's list");
}

/// A followed run is marked recovered in its run record; a sent one is not.
#[tokio::test(start_paused = true)]
async fn a_followed_run_is_marked_recovered_in_its_run_record() {
    use crate::search::background::HistorianWriter;
    use crate::summary::telemetry::Record;

    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let followed = Record::start(HistorianWriter::detached(), job.session.clone(), None);
    let summarized = run::run_tracked(&runner, Some(&db), &request, Some(followed.clone()))
        .await
        .unwrap();
    assert!(summarized.is_some());
    assert!(followed.is_recovered());

    let (_sent_dir, sent_db) = store();
    let sent = Record::start(HistorianWriter::detached(), job.session.clone(), None);
    let summarized = run::run_tracked(&runner, Some(&sent_db), &job, Some(sent.clone()))
        .await
        .unwrap();
    assert!(summarized.is_some());
    assert!(!sent.is_recovered());
}

/// The sending process is lost while the run of its first retry is active,
/// before it reported anything: the record names the retry's child and run.
async fn lose_during_retry(runner: &Runner, db: &ContextDb, job: &Request) {
    *runner.hold_retry.lock().unwrap() = true;
    tokio::select! {
        biased;
        () = runner.retry_read.notified() => {}
        result = run::run(runner, Some(db), job) => {
            panic!("the sender ended before it was lost: {result:?}")
        }
    }
    assert_eq!(runner.sends(), 2, "the first run and its retry");
    assert!(records(db)[0].1.as_deref().unwrap().ends_with(":retry1"));
    *runner.active_reads.lock().unwrap() = Some(0);
    as_earlier_process(db);
}

/// A retry's run is given up when its chat is set up, before the runner is
/// read; nothing is reported for its routing decision, and the next pass
/// may send once after a newer message, but not for the same history.
async fn assert_lost_retry_waits_for_new_history(runner: &Runner, db: &ContextDb, job: &Request) {
    let reads = *runner.reads.lock().unwrap();
    let log = crate::test_log::capture();
    assert!(
        following(db, job).is_none(),
        "a retry's run is not followed"
    );
    assert_eq!(states_of(db), ["superseded"]);
    assert_eq!(
        *runner.reads.lock().unwrap(),
        reads,
        "the runner is not read"
    );
    let text = log.text();
    assert!(
        text.contains("outcome=given_up") && text.contains("reason=retry_run"),
        "{text}"
    );
    assert!(
        runner.bodies("decision-1").is_empty(),
        "nothing is reported"
    );
    let gate = payer_gate(db, &job.session).expect("the unread retry might have run");
    assert!(gate.blocks(run::now_ms(), job.newest_at_send));
    let mut job = job.clone();
    job.newest_at_send += 1;
    assert!(!gate.blocks(run::now_ms(), job.newest_at_send));
    *runner.end.lock().unwrap() = End::Completed;
    assert!(run::run(runner, Some(db), &job).await.unwrap().is_some());
    assert_eq!(runner.sends(), 3, "the next pass sends once");
    assert!(runner.bodies("decision-1").is_empty());
}

/// A first run that failed transient and paid, then a retry the process
/// was lost during: the sending process would have reported both runs, so
/// the retry is not followed.
#[tokio::test(start_paused = true)]
async fn a_retry_after_a_paid_first_run_is_given_up_unread_until_new_history() {
    let (_dir, db) = store();
    let runner = Runner::new(End::RetryNow);
    let job = job();
    lose_during_retry(&runner, &db, &job).await;
    assert_lost_retry_waits_for_new_history(&runner, &db, &job).await;
}

/// An unpaid first run, then a paid retry that meets an account wait after
/// the process was lost: not followed either.
#[tokio::test(start_paused = true)]
async fn a_retry_that_met_an_account_wait_is_given_up_unread_until_new_history() {
    let (_dir, db) = store();
    let runner = Runner::new(End::RetryNow);
    *runner.retry_end.lock().unwrap() = End::AccountWait;
    runner
        .usage_by_run
        .lock()
        .unwrap()
        .insert("run-1".into(), None);
    let job = job();
    lose_during_retry(&runner, &db, &job).await;
    assert_lost_retry_waits_for_new_history(&runner, &db, &job).await;
}

/// Routing refusing a follower's report is logged with a closed word and
/// does not stop the follow from publishing.
#[tokio::test(start_paused = true)]
async fn a_refused_report_is_logged_and_the_follow_goes_on() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let child = runner.sends.lock().unwrap()[0].0.clone();
    runner.routed.lock().unwrap().insert(
        ("decision-1".into(), format!("run:{child}:turn1")),
        json!({"another": "report"}),
    );
    let log = crate::test_log::capture();
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(summarized.is_some(), "the answer is still used");
    assert!(runner.reports().is_empty(), "nothing counted again");
    let text = log.text();
    assert!(
        text.contains("routing refused a followed first turn's report")
            && text.contains("refusal=report_conflict"),
        "{text}"
    );
}

/// Four messages from ordinal 5, each saying `topic`.
fn entries_at_five(topic: &str) -> Vec<Entry> {
    let mut entries = entries(topic);
    for (offset, entry) in entries.iter_mut().enumerate() {
        entry.ordinal = offset as u64 + 5;
        entry.mid = format!("m{}", entry.ordinal);
        entry.written_at = entry.ordinal;
        for part in &mut entry.parts {
            part.tag = Some(entry.ordinal);
        }
    }
    entries
}

/// A job over messages 5 to 8 after one earlier summary of messages 1 to 4
/// whose text is `text`: the first turn shows it as a session reference.
fn job_after_summary(text: &str) -> Request {
    let mut job = job();
    job.from = 5;
    job.until = 9;
    job.summaries.push(crate::context_db::StoredCompartment {
        sequence: 0,
        start_message: 1,
        end_message: 4,
        start_message_id: "m1".into(),
        end_message_id: "m4".into(),
        title: "Earlier work".into(),
        content: text.into(),
        p1: Some(text.into()),
        importance: 50,
        ..crate::context_db::StoredCompartment::default()
    });
    job
}

/// An earlier summary shown beside the chunk is part of the question: an
/// answer asked beside another text of it is given up, not used.
#[tokio::test(start_paused = true)]
async fn an_answer_asked_beside_another_reference_text_is_given_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.entries.lock().unwrap() = entries_at_five("the new chunk");
    send_and_stop(&runner, &db, &job_after_summary("the old reference text")).await;
    let log = crate::test_log::capture();
    let request = following(&db, &job_after_summary("the replacement reference text"))
        .expect("the record is followed");
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(runner.sends(), 1, "nothing is sent");
    assert!(runner.reports().is_empty());
    assert!(log.text().contains("reason=prompts_changed"));
}

/// The routed model the scripted runner answers with.
fn test_model() -> ModelRef {
    ModelRef::new("test", "model")
}

/// The identity of the first turn this build sends for `job` over
/// `entries` on `model` with `output_tokens`, built as a follower builds it.
async fn identity_of(
    db: &ContextDb,
    job: &Request,
    entries: &[Entry],
    prompts: &Arc<SummaryPrompts>,
    model: &ModelRef,
    output_tokens: u64,
) -> String {
    identity_with(
        &turn_one::Sent::default(),
        db,
        job,
        entries,
        prompts,
        model,
        output_tokens,
    )
}

/// [`identity_of`], for a send that carried what `sent` records.
fn identity_with(
    sent: &turn_one::Sent,
    db: &ContextDb,
    job: &Request,
    entries: &[Entry],
    prompts: &Arc<SummaryPrompts>,
    model: &ModelRef,
    output_tokens: u64,
) -> String {
    let child = Child {
        session: SessionRef::new(
            job.session.runner.clone(),
            job.session.harness.clone(),
            "child",
        ),
        payer: crate::client::Payer::Unnamed,
        project_root: None,
    };
    let recorded = run::Recorded {
        child: &child,
        model,
        decision_id: "decision-1",
        route_key: "test/model",
        output_tokens,
        window: fit::Window {
            counter: crate::count::Counter::for_model(Some("test/model")),
            context_window: 400_000,
        },
        sent,
    };
    run::rebuild_turn_one(db, job, entries, recorded, prompts)
        .unwrap()
        .expect("a chunk")
        .identity
}

fn prompts() -> Arc<SummaryPrompts> {
    SummaryPrompts::for_context(None).unwrap()
}

#[tokio::test]
async fn a_reference_text_is_part_of_the_identity() {
    let (_dir, db) = store();
    let entries = entries_at_five("the chunk");
    let identity = |text: &'static str| {
        let (db, entries) = (&db, &entries);
        async move {
            let job = job_after_summary(text);
            identity_of(db, &job, entries, &prompts(), &test_model(), 32_000).await
        }
    };
    assert_ne!(identity("one text").await, identity("another text").await);
}

#[tokio::test]
async fn a_seed_example_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    let shown = prompts();
    assert!(
        shown.seeds_per_call > 0 && !shown.seeds.is_empty(),
        "the profile shows seed examples"
    );
    let mut changed = (*shown).clone();
    for seed in &mut changed.seeds {
        seed.block.push_str(" changed");
    }
    assert_ne!(
        identity_of(&db, &job, &entries, &shown, &test_model(), 32_000).await,
        identity_of(
            &db,
            &job,
            &entries,
            &Arc::new(changed),
            &test_model(),
            32_000
        )
        .await
    );
}

/// A first turn carries no memory block: its facts are compared with the
/// memories by the second turn. What memory changes in it is the memory
/// setting, which asks for facts or for none.
#[tokio::test]
async fn the_memory_setting_is_part_of_the_identity() {
    let (_dir, db) = store();
    let entries = entries("the chunk");
    let mut without = job();
    without.memory_enabled = false;
    assert_ne!(
        identity_of(&db, &job(), &entries, &prompts(), &test_model(), 32_000).await,
        identity_of(&db, &without, &entries, &prompts(), &test_model(), 32_000).await
    );
}

/// Message 3 as words the person spoke during a turn: the prompt then marks
/// them and carries the note on that mark.
fn with_mid_turn_words(mut entries: Vec<Entry>) -> Vec<Entry> {
    use cortexkit_role_compaction::read::HostFrame;
    use cortexkit_role_llm_runner::attribution::host_frames::{
        CLAUDE_CODE_MID_TURN, CLAUDE_CODE_MID_TURN_HEAD, CLAUDE_CODE_MID_TURN_TAIL,
    };
    entries[2] = Entry::new(
        3,
        "m3",
        Role::System,
        3,
        vec![Part::new(
            "words",
            PartBody::Text {
                text: format!(
                    "{CLAUDE_CODE_MID_TURN_HEAD}message 3 the chunk{CLAUDE_CODE_MID_TURN_TAIL}"
                )
                .into(),
            },
        )
        .with_tag(3)],
    )
    .with_host_frame(
        HostFrame::new(
            "words",
            CLAUDE_CODE_MID_TURN,
            CLAUDE_CODE_MID_TURN_HEAD.len() as u32,
            CLAUDE_CODE_MID_TURN_TAIL.len() as u32,
        ),
        true,
    )
    .unwrap();
    entries
}

#[tokio::test]
async fn the_mid_turn_note_is_part_of_the_identity() {
    let (_dir, db) = store();
    let job = job();
    let plain = entries("the chunk");
    let framed = with_mid_turn_words(plain.clone());
    let counter = crate::count::Counter::for_model(Some("test/model"));
    let marks = |entries: &[Entry]| {
        chunk::build_with(entries, u64::MAX, chunk::Lines::PerMessage, counter)
            .unwrap()
            .marks_mid_turn
    };
    assert!(marks(&framed) && !marks(&plain));
    assert_ne!(
        identity_of(&db, &job, &plain, &prompts(), &test_model(), 32_000).await,
        identity_of(&db, &job, &framed, &prompts(), &test_model(), 32_000).await
    );
}

#[tokio::test]
async fn the_output_limit_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    assert_ne!(
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 32_000).await,
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 16_000).await
    );
}

#[tokio::test]
async fn the_model_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    assert_ne!(
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 32_000).await,
        identity_of(
            &db,
            &job,
            &entries,
            &prompts(),
            &ModelRef::new("test", "other"),
            32_000
        )
        .await
    );
}

/// The options a reply is validated with are not in the prompt, but an
/// answer checked under other options is not the answer that was asked for.
#[tokio::test]
async fn the_validation_options_are_part_of_the_identity() {
    let (_dir, db) = store();
    let entries = entries("the chunk");
    let mut emergency = job();
    emergency.emergency = true;
    assert_ne!(
        identity_of(&db, &job(), &entries, &prompts(), &test_model(), 32_000).await,
        identity_of(&db, &emergency, &entries, &prompts(), &test_model(), 32_000).await
    );
}

/// Two module instances opened fresh over the store a send left build the
/// identity the send recorded. (The prompt texts are cached per process, so
/// both instances share them; the restart over the real wire is the proof
/// across processes.)
#[tokio::test(start_paused = true)]
async fn two_fresh_module_instances_build_the_identity_the_send_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let (_, _, request) = records(&db).remove(0);
    assert_eq!(request["routeKey"], "test/model");
    assert_eq!(request["contextWindow"], 400_000);
    let mut sent = job.clone();
    sent.until = request["until"].as_u64().unwrap();
    let entries = runner.entries.lock().unwrap().clone();
    let output_tokens = request["outputTokens"].as_u64().unwrap();
    let mut built = Vec::new();
    for _ in 0..2 {
        let fresh = ContextDb::open(&path).unwrap();
        built.push(
            identity_of(
                &fresh,
                &sent,
                &entries,
                &prompts(),
                &test_model(),
                output_tokens,
            )
            .await,
        );
    }
    assert_eq!(built[0], built[1]);
    assert_eq!(request["sendDigest"].as_str(), Some(built[0].as_str()));
}

/// Four messages, each larger than a chunk's whole budget.
fn large_entries() -> Vec<Entry> {
    (1..=4)
        .map(|ordinal| {
            let mut part = Part::new(
                "p",
                PartBody::Text {
                    text: format!("message {ordinal} {}", "word ".repeat(60_000)).into(),
                },
            );
            part.tag = Some(ordinal);
            let role = if ordinal % 2 == 1 {
                Role::User
            } else {
                Role::Assistant
            };
            Entry::new(ordinal, format!("m{ordinal}"), role, ordinal, vec![part])
        })
        .collect()
}

/// A chunk cut to its budget left messages out. The follower reads the
/// messages up to where the send read them, so it builds the same send and
/// uses the answer.
#[tokio::test(start_paused = true)]
async fn a_chunk_cut_to_its_budget_is_followed_over_the_messages_it_was_built_from() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.entries.lock().unwrap() = large_entries();
    let mut job = job();
    job.force_keep_last_compartment = true;
    send_and_stop(&runner, &db, &job).await;
    let (_, _, recorded) = &records(&db)[0];
    assert_eq!(recorded["hasMore"], true, "{recorded}");
    assert!(recorded["chunkEnd"].as_u64().unwrap() < 4, "{recorded}");
    let log = crate::test_log::capture();
    let request = following(&db, &job).expect("the record is followed");
    let followed = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(followed.is_some(), "{}", log.text());
    assert_eq!(runner.sends(), 1);
}

#[tokio::test]
async fn the_temperature_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    let with_temperature = turn_one::Sent {
        temperature: serde_json::Number::from_f64(0.1),
        tools_removed: false,
    };
    assert_ne!(
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 32_000).await,
        identity_with(
            &with_temperature,
            &db,
            &job,
            &entries,
            &prompts(),
            &test_model(),
            32_000
        )
    );
}

/// A resend after a proven non-delivery leaves the tool list out; the
/// rebuild leaves it out for a record that says so.
#[tokio::test]
async fn the_tool_list_a_resend_left_out_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    let resent = turn_one::Sent {
        temperature: None,
        tools_removed: true,
    };
    assert_ne!(
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 32_000).await,
        identity_with(
            &resent,
            &db,
            &job,
            &entries,
            &prompts(),
            &test_model(),
            32_000
        )
    );
}

/// A run is followed with the temperature it was sent with, whatever the
/// runner declares to the later process, and its answer is published. The
/// follow asks the runner nothing about it.
#[tokio::test(start_paused = true)]
async fn a_run_is_followed_with_the_temperature_it_was_sent_with() {
    for sent_with in [true, false] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        *runner.temperature.lock().unwrap() = sent_with;
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        assert_eq!(
            runner.sends.lock().unwrap()[0].1.runner_params["generation"]
                .get("temperature")
                .is_some(),
            sent_with
        );
        // The later process's runner would choose the other.
        *runner.temperature.lock().unwrap() = !sent_with;
        *runner.temperature_reads.lock().unwrap() = 0;
        let request = following(&db, &job).expect("the record is followed");
        let summarized = run::run(&runner, Some(&db), &request)
            .await
            .unwrap()
            .expect("the answer is used");
        assert_eq!(runner.sends(), 1, "{sent_with}");
        assert_eq!(*runner.temperature_reads.lock().unwrap(), 0, "{sent_with}");
        publish(&db, &job, &summarized);
        assert_eq!(states_of(&db), ["published"], "{sent_with}");
    }
}

/// A record that does not say what was sent, or what the send carried that
/// the store cannot give back, cannot be compared with what this build would
/// send: it is given up before the runner is read.
#[tokio::test(start_paused = true)]
async fn a_record_without_the_identity_of_its_send_is_given_up_unread() {
    for missing in [
        "sendDigest",
        "sentTemperature",
        "toolsRemoved",
        "wrapup",
        "floorLift",
    ] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_remove(request_json, ?1)",
                [format!("$.{missing}")],
            )
        })
        .unwrap();
        let reads = *runner.reads.lock().unwrap();
        let log = crate::test_log::capture();
        assert!(following(&db, &job).is_none(), "{missing}");
        assert_eq!(states_of(&db), ["superseded"], "{missing}");
        assert_eq!(
            *runner.reads.lock().unwrap(),
            reads,
            "{missing}: the runner is not read"
        );
        assert!(log.text().contains("reason=record_incomplete"), "{missing}");
    }
}

/// A first send proven not delivered is repeated in the same child with the
/// creation-only tool member removed. The recorded run and an unchanged-store
/// follow should still agree on that actual send's identity.
#[tokio::test(start_paused = true)]
async fn recheck_not_delivered_resend_is_followed_over_unchanged_store() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.not_delivered_first.lock().unwrap() = true;
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    assert_eq!(runner.sends(), 2, "the proven non-delivery is resent once");
    {
        let sends = runner.sends.lock().unwrap();
        assert_eq!(sends[0].1.runner_params["tools"], json!([]));
        assert!(sends[1].1.runner_params.get("tools").is_none());
    }
    let request = following(&db, &job).expect("the record is followed");
    let log = crate::test_log::capture();
    let followed = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(
        followed.is_some(),
        "the unchanged send should be followed, not given up: {}",
        log.text()
    );
    assert_eq!(runner.sends(), 2, "the follow sends nothing");
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_follow_supersedes_proven_non_delivery() {
    check_catalog_withdrawn_follow(false, false).await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_follow_reports_paid_usage_once() {
    check_catalog_withdrawn_follow(true, false).await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_follow_checks_the_send_that_omitted_creation_tools() {
    check_catalog_withdrawn_follow(false, true).await;
}

async fn check_catalog_withdrawn_follow(paid: bool, tools_removed: bool) {
    use run::catalog_withdrawn_tests::vectors;
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.not_delivered_first.lock().unwrap() = tools_removed;
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let sends_before = if tools_removed { 2 } else { 1 };
    assert_eq!(runner.sends(), sends_before);
    let (child, send_id) = {
        let sends = runner.sends.lock().unwrap();
        let (child, send) = sends.last().unwrap();
        assert_eq!(send.runner_params.get("tools").is_none(), tools_removed);
        (child.clone(), send.send_id.clone())
    };
    assert_eq!(
        send_id,
        if tools_removed {
            format!("{child}:not-delivered:1")
        } else {
            child
        }
    );
    let vector = &vectors()["runs"][usize::from(paid)];
    let mut result: RunResult = serde_json::from_value(vector["result"].clone()).unwrap();
    result.run_id = format!("run-{sends_before}");
    if !paid {
        let mut receipt: SendReply = serde_json::from_value(vector["send_status"].clone()).unwrap();
        receipt.run_id = Some(result.run_id.clone());
        *runner.send_receipt.lock().unwrap() = Some((send_id.clone(), receipt));
    }
    *runner.catalog_result.lock().unwrap() = Some(result);
    let request = following(&db, &job).expect("the restarted process follows the persisted run");
    let capture = crate::test_log::capture();
    let error = run::run(&runner, Some(&db), &request).await.unwrap_err();
    let wait = match error {
        SummaryError::NeverRan(wait) if !paid => wait,
        SummaryError::PaidThenWait { wait, .. } if paid => wait,
        error => panic!("expected withdrawal wait, got {error:?}"),
    };
    assert_eq!(wait.code, "catalog_withdrawn");
    assert_eq!(wait.until_ms - wait.at_ms, 60_000);
    assert_eq!(states_of(&db), ["superseded"]);
    let log = capture.text();
    assert!(log.contains("reason=catalog_withdrawn"), "{log}");
    assert_eq!(runner.sends(), sends_before);
    assert_eq!(*runner.selects.lock().unwrap(), 1);
    let reports = runner.bodies("decision-1");
    assert_eq!(reports.len(), 1);
    if paid {
        assert!(runner.receipt_queries.lock().unwrap().is_empty());
        assert!(matches!(
            &runner.reports()[..],
            [(Outcome::Failed, Some(_))]
        ));
        assert_eq!(reports[0]["usage"]["input_tokens"], 400);
        assert_eq!(reports[0]["usage"]["cached_input_tokens"], 16_000);
        assert_eq!(reports[0]["usage"]["cache_write_tokens"], 1_000);
        assert_eq!(reports[0]["usage"]["output_tokens"], 220);
    } else {
        assert_eq!(*runner.receipt_queries.lock().unwrap(), [send_id]);
        assert_eq!(runner.reports(), [(Outcome::Cancelled, None)]);
        assert!(reports[0]["usage"].is_null());
    }
    assert!(following(&db, &job).is_none());
}

/// A follow of an active run reads no capability of the runner, and a stop
/// during it ends it within the stop's budget (five seconds in
/// `stop_session`) on the paused clock.
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_follow_reads_no_capability_and_ends_within_its_budget() {
    let (_dir, db) = store();
    let db = Arc::new(db);
    let runner = Arc::new(Runner::new(End::Completed));
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.temperature_reads.lock().unwrap() = 0;
    *runner.active_reads.lock().unwrap() = None;
    let request = following(&db, &job).unwrap();
    let started = tokio::time::Instant::now();
    let result = stop_during(&runner, &db, request, StopAt::Reading).await;
    assert!(
        matches!(result, Err(SummaryError::SessionStopped(_))),
        "{result:?}"
    );
    assert!(
        started.elapsed() <= std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(*runner.temperature_reads.lock().unwrap(), 0);
}

/// A first turn sent by "Summarize history" says so in its send record, and
/// every first turn keeps the floor lift it spent (ids only), so a later
/// process that follows it counts a publication for the wrap-up and gives a
/// given-up run's lift back.
#[tokio::test(start_paused = true)]
async fn a_runs_send_record_keeps_its_wrapup_and_floor_lift() {
    let lift = FloorLift {
        mark: Some((4, "m4".into())),
        lifted_before: Some("m1".into()),
    };
    for (wrapup, floor_lift) in [(true, None), (false, Some(lift.clone())), (false, None)] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let mut job = job();
        job.trigger = wrapup.then_some("wrapup");
        job.floor_lift.clone_from(&floor_lift);
        send_and_stop(&runner, &db, &job).await;
        let (_, _, request) = &records(&db)[0];
        assert_eq!(request["wrapup"], wrapup, "{request}");
        assert!(request.get("floorLift").is_some(), "{request}");
        let follow = following(&db, &job).expect("followed").follow.unwrap();
        assert_eq!(follow.floor_lift(), floor_lift.as_ref(), "{request}");
    }
}

/// A follow's runner calls are the recorded run's status and result and the
/// transcript reads its rebuild needs: one page for this chunk. It reads no
/// capability, picks no route and sends nothing.
#[tokio::test(start_paused = true)]
async fn a_follow_reads_the_transcript_it_rebuilds_from_and_nothing_else() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.transcript_reads.lock().unwrap() = 0;
    *runner.temperature_reads.lock().unwrap() = 0;
    let request = following(&db, &job).unwrap();
    let followed = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the answer is usable");
    assert!(!followed.validated.compartments.is_empty());
    assert_eq!(*runner.transcript_reads.lock().unwrap(), 1, "one page");
    assert_eq!(
        *runner.temperature_reads.lock().unwrap(),
        0,
        "no capability"
    );
    assert_eq!(*runner.selects.lock().unwrap(), 1, "no route is picked");
    assert_eq!(runner.sends(), 1, "nothing is sent");
}

/// A transcript read that fails gives the run up, unreported.
#[tokio::test(start_paused = true)]
async fn a_transcript_read_that_fails_gives_the_run_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.transcript_fails.lock().unwrap() = true;
    let request = following(&db, &job).unwrap();
    let log = crate::test_log::capture();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(log.text().contains("reason=unread"), "{}", log.text());
    crate::reads::test_support::assert_one_failure(
        &log.text(),
        "summary_chunk",
        "none",
        "no_answer",
    );
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
    assert_eq!(runner.sends(), 1);
}

/// A stop while the follow's transcript read is held, and never let go,
/// ends the follow within the stop's five-second budget on the paused clock.
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_transcript_read_does_not_wait_for_it() {
    use crate::stop_session::{Kind, Sessions};

    let (_dir, db) = store();
    let db = Arc::new(db);
    let runner = Arc::new(Runner::new(End::Completed));
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.active_reads.lock().unwrap() = None;
    *runner.cancel_accepted.lock().unwrap() = true;
    *runner.status_state.lock().unwrap() = Some(states::ACTIVE);
    *runner.transcript_pause.lock().unwrap() = true;
    let request = following(&db, &job).unwrap();
    let sessions = Arc::new(Sessions::default());
    let owner = request.session.clone();
    let mut work = tokio::spawn({
        let (sessions, runner, db, owner) =
            (sessions.clone(), runner.clone(), db.clone(), owner.clone());
        async move {
            sessions
                .track(
                    &owner,
                    Kind::Summary,
                    None,
                    run::run(runner.as_ref(), Some(db.as_ref()), &request),
                )
                .await
        }
    });
    tokio::select! {
        biased;
        () = runner.transcript_started.notified() => {}
        result = &mut work => panic!("the follow ended before the transcript read: {result:?}"),
    }
    let started = tokio::time::Instant::now();
    let stop = tokio::spawn({
        let (sessions, owner) = (sessions.clone(), owner.clone());
        async move { sessions.stop(owner, "stop".into()).await }
    });
    let result = work.await.unwrap();
    stop.await.unwrap();
    assert!(
        matches!(result, Err(SummaryError::SessionStopped(_))),
        "{result:?}"
    );
    assert!(started.elapsed() <= std::time::Duration::from_secs(5));
    assert_eq!(runner.sends(), 1);
    assert_eq!(states_of(&db), ["dispatched"]);
}

/// A stop admitted while a give-up's store write is paused, before it asks
/// for a stop, is a stop, as a stop during the status, transcript and result
/// reads is: the follow ends `SessionStopped`, the run is reported cancelled
/// once, and the record stays for a later process.
#[tokio::test(start_paused = true)]
async fn cut_down_stop_during_the_give_up_store_write_is_a_stop() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let started = tokio::time::Instant::now();
    let (result, reply) = gate::stop_inside_give_up(
        &request.session,
        gate::At::BeforeStopCheck,
        run::run(&runner, Some(&db), &request),
    )
    .await;
    let elapsed = started.elapsed();
    let reply = reply.expect("the give-up paused in its store write");
    let record = states_of(&db);
    let reports = runner.bodies("decision-1");
    assert!(
        matches!(result, Err(SummaryError::SessionStopped(_))),
        "a stop during the store write ended as a give-up: {result:?}; record={record:?}; reports={reports:?}; elapsed={elapsed:?}"
    );
    assert!(elapsed <= std::time::Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(record, ["dispatched"], "a stop keeps the record");
    assert_eq!(reports.len(), 1, "the stop reports cancelled once");
    assert_eq!(runner.reports().len(), 1);
    assert_eq!(runner.reports()[0].0, Outcome::Cancelled);
    // The run had ended before the stop, and the stop says so.
    assert_eq!(reply.items.len(), 1);
    assert_eq!(reply.items[0].outcome, "already_finished");
    assert_eq!(reply.items[0].id.as_deref(), Some(RUN));
}

/// Where a give-up meets a stop of the chat admitted just before its write.
#[derive(Clone, Copy, Debug)]
enum GiveUpSite {
    /// Before the run is read: the memory setting changed since the send.
    MemoryChanged,
    /// While the run's messages are read: they changed since the send.
    ChunkChanged,
    /// After the result is read: the run failed.
    RunNotCompleted,
    /// After the result is read: the reply does not validate.
    ReplyInvalid,
}

/// Every give-up of a running follow asks for a stop immediately before it
/// writes, and a stop admitted by then ends the follow as a stop at that
/// point of an ordinary run ends it. Before the run is read: a stop before
/// the send, with nothing reported. While the run's state and messages are
/// read: the give-up is not written and the result wait meets the stop. Once
/// the result is read: a stop in the result wait, reported cancelled once.
/// Each keeps the record for a later process, and sends nothing.
#[tokio::test(start_paused = true)]
async fn a_stop_admitted_before_any_give_up_is_written_is_a_stop() {
    for site in [
        GiveUpSite::MemoryChanged,
        GiveUpSite::ChunkChanged,
        GiveUpSite::RunNotCompleted,
        GiveUpSite::ReplyInvalid,
    ] {
        let end = match site {
            GiveUpSite::RunNotCompleted => End::Failed,
            GiveUpSite::ReplyInvalid => End::Invalid,
            GiveUpSite::MemoryChanged | GiveUpSite::ChunkChanged => End::Completed,
        };
        let (_dir, db) = store();
        let runner = Runner::new(end);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        let mut request = following(&db, &job).unwrap();
        match site {
            GiveUpSite::MemoryChanged => request.memory_enabled = false,
            GiveUpSite::ChunkChanged => {
                *runner.entries.lock().unwrap() = entries("about the release");
            }
            GiveUpSite::RunNotCompleted | GiveUpSite::ReplyInvalid => {}
        }
        let (result, reply) = gate::stop_inside_give_up(
            &request.session,
            gate::At::BeforeStopCheck,
            run::run(&runner, Some(&db), &request),
        )
        .await;
        let reply = reply.unwrap_or_else(|| panic!("{site:?}: no give-up paused"));
        assert!(
            matches!(result, Err(SummaryError::SessionStopped(_))),
            "{site:?}: {result:?}"
        );
        assert_eq!(states_of(&db), ["dispatched"], "{site:?}");
        assert_eq!(runner.sends(), 1, "{site:?}");
        let (reported, item) = match site {
            // Nothing was read, so nothing is reported, and the stop found
            // no run to stop.
            GiveUpSite::MemoryChanged => (vec![], ("stopped", None)),
            _ => (
                vec![Outcome::Cancelled],
                ("already_finished", Some(RUN.to_owned())),
            ),
        };
        let outcomes: Vec<Outcome> = runner.reports().into_iter().map(|(o, _)| o).collect();
        assert_eq!(outcomes, reported, "{site:?}");
        assert_eq!(
            (reply.items[0].outcome.as_str(), reply.items[0].id.clone()),
            item,
            "{site:?}"
        );
    }
}

/// A stop admitted once a give-up's step is over finds the follow ended,
/// wherever it gave up: the record is given up, nothing is reported, and the
/// stop is answered at once as a stop of a run that had already finished,
/// never as one it stopped or could not stop. The chat then has no run; what
/// such a stop does to it is the ordinary stop of an idle chat (see the
/// session's test of the same name).
#[tokio::test(start_paused = true)]
async fn a_stop_admitted_after_the_give_up_asked_finds_the_follow_ended() {
    for site in GIVE_UP_SITES {
        let (result, reply, db, runner, _dir) = stop_at(site, gate::At::AfterTheEnding).await;
        assert_follow_ended(site, &result, reply.as_deref(), &db, &runner);
    }
}

/// The stop question and the give-up's write are one step under the lock
/// that admits stops: a stop requested while the step runs is admitted only
/// after the record is written, and finds the follow ended, wherever it gave
/// up. No stop comes between the question and the write.
#[tokio::test(start_paused = true)]
async fn a_stop_requested_while_a_give_up_is_written_finds_the_follow_ended() {
    for site in GIVE_UP_SITES {
        let (result, reply, db, runner, _dir) = stop_at(site, gate::At::InsideTheEnding).await;
        assert_follow_ended(site, &result, reply.as_deref(), &db, &runner);
    }
}

/// A stop admitted at the last point before a give-up's step, when the
/// give-up has chosen to give up and holds the store's connection, is a stop:
/// before the runner is read, while its run is read, and after its result
/// is read. The follow ends `SessionStopped`, keeps its record, and the stop
/// reply agrees with the ending, as for a stop admitted earlier.
#[tokio::test(start_paused = true)]
async fn final_stop_after_the_check_but_before_a_pre_result_give_up_write_is_a_stop() {
    let mut wrong_endings = Vec::new();
    for site in GIVE_UP_SITES {
        let (result, reply, db, runner, _dir) = stop_at(site, gate::At::BeforeStopLock).await;
        let reply = reply.unwrap_or_else(|| panic!("{site:?}: no give-up paused"));
        let record = states_of(&db);
        let reports: Vec<Outcome> = runner.reports().into_iter().map(|(o, _)| o).collect();
        let item = (reply.items[0].outcome.clone(), reply.items[0].id.clone());
        let expected = match site {
            GiveUpSite::MemoryChanged => (vec![], ("stopped".to_owned(), None)),
            _ => (
                vec![Outcome::Cancelled],
                ("already_finished".to_owned(), Some(RUN.to_owned())),
            ),
        };
        if !matches!(result, Err(SummaryError::SessionStopped(_)))
            || record != ["dispatched"]
            || (reports.clone(), item.clone()) != expected
        {
            wrong_endings.push((site, format!("{result:?}"), record, reports, item));
        }
    }
    assert!(
        wrong_endings.is_empty(),
        "stops admitted before the give-up marks were written became give-ups: {wrong_endings:?}"
    );
}

const GIVE_UP_SITES: [GiveUpSite; 4] = [
    GiveUpSite::MemoryChanged,
    GiveUpSite::ChunkChanged,
    GiveUpSite::RunNotCompleted,
    GiveUpSite::ReplyInvalid,
];

/// Follow a record that gives its run up at `site`, and admit a stop of the
/// chat while the give-up is paused `at`.
async fn stop_at(
    site: GiveUpSite,
    at: gate::At,
) -> (
    Result<Option<Summarized>, SummaryError>,
    Option<Arc<cortexkit_role_tool_provider::stop_session::StopSessionReply>>,
    ContextDb,
    Runner,
    tempfile::TempDir,
) {
    let end = match site {
        GiveUpSite::RunNotCompleted => End::Failed,
        GiveUpSite::ReplyInvalid => End::Invalid,
        GiveUpSite::MemoryChanged | GiveUpSite::ChunkChanged => End::Completed,
    };
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let runner = Runner::new(end);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let mut request = following(&db, &job).unwrap();
    match site {
        GiveUpSite::MemoryChanged => request.memory_enabled = false,
        GiveUpSite::ChunkChanged => {
            *runner.entries.lock().unwrap() = entries("about the release");
        }
        GiveUpSite::RunNotCompleted | GiveUpSite::ReplyInvalid => {}
    }
    let (result, reply) =
        gate::stop_inside_give_up(&request.session, at, run::run(&runner, Some(&db), &request))
            .await;
    (result, reply, db, runner, dir)
}

/// The follow gave its run up and a later stop found it ended.
fn assert_follow_ended(
    site: GiveUpSite,
    result: &Result<Option<Summarized>, SummaryError>,
    reply: Option<&cortexkit_role_tool_provider::stop_session::StopSessionReply>,
    db: &ContextDb,
    runner: &Runner,
) {
    let reply = reply.unwrap_or_else(|| panic!("{site:?}: the give-up never paused"));
    assert!(matches!(result, Ok(None)), "{site:?}: {result:?}");
    assert_eq!(states_of(db), ["superseded"], "{site:?}");
    assert!(runner.reports().is_empty(), "{site:?}: nothing reported");
    assert_eq!(runner.sends(), 1, "{site:?}");
    assert_eq!(
        reply.items.len(),
        1,
        "{site:?}: the stop is answered, not lost"
    );
    assert_eq!(reply.items[0].outcome, "already_finished", "{site:?}");
    assert_eq!(reply.items[0].id.as_deref(), Some(RUN), "{site:?}");
}

fn final_context_tables(db: &ContextDb) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
    db.with_connection(|conn| {
        let names = {
            let mut statement = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let mut tables = std::collections::BTreeMap::new();
        for name in names {
            let quoted = name.replace('"', "\"\"");
            let mut statement = conn.prepare(&format!("SELECT * FROM \"{quoted}\"")).unwrap();
            let columns = statement.column_count();
            let rows = statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|column| {
                            let value = row.get::<_, rusqlite::types::Value>(column)?;
                            Ok::<String, rusqlite::Error>(format!("{value:?}"))
                        })
                        .collect::<Result<Vec<_>, rusqlite::Error>>()
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            tables.insert(name, rows);
        }
        tables
    })
}

/// A non-stop give-up writes its own send record and no other context.db
/// table: no compartment, memory, search, health or other store-wide state.
#[tokio::test(start_paused = true)]
async fn final_give_up_writes_no_context_table_but_its_send_record() {
    let (_dir, db) = store();
    let db = Arc::new(db);
    let runner = Arc::new(Runner::new(End::Completed));
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let before = final_context_tables(&db);
    let result = run_to(&runner, &db, request, Case::Ends(End::Failed)).await;
    assert!(matches!(result, Ok(None)), "{result:?}");
    let after = final_context_tables(&db);
    let changed: Vec<&str> = before
        .keys()
        .chain(after.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|name| before.get(*name) != after.get(*name))
        .map(String::as_str)
        .collect();
    assert_eq!(
        changed,
        ["memory_stage_attempts"],
        "changed tables: {changed:?}"
    );
}

/// A failed transcript read is already the reason to give up. It must not
/// wait for the result and then read the same failing transcript a second time.
#[tokio::test(start_paused = true)]
async fn final_transcript_failure_gives_up_without_a_second_transcript_read() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.transcript_fails.lock().unwrap() = true;
    *runner.transcript_reads.lock().unwrap() = 0;
    let request = following(&db, &job).unwrap();
    let result = run::run(&runner, Some(&db), &request).await;
    assert!(matches!(result, Ok(None)), "{result:?}");
    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(*runner.transcript_reads.lock().unwrap(), 1);
}
