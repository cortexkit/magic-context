use super::tests::store_with_candidates;
use super::*;
use crate::client::ClientError;
use crate::summary::run::never_ran_tests::{active, completed, Client};
use cortexkit_role_llm_runner::send::{states, SendReply};

#[path = "restart_transport_tests.rs"]
mod transport;

fn reply() -> cortexkit_role_llm_runner::run::RunResult {
    completed(
        json!({"result":{"step":"turn_two","decisions":[
            {"fact_id":1,"action":"new","check":"new fact"},
            {"fact_id":2,"action":"new","check":"new fact"},
        ]}})
        .to_string(),
    )
}

fn row(db: &ContextDb, stage: &str) -> StageRow {
    db.with_connection(|conn| stage_row(conn, stage))
        .unwrap()
        .unwrap()
}

fn update(db: &ContextDb, stage: &str, change: impl FnOnce(&mut Value)) {
    let mut request = row(db, stage).request;
    change(&mut request);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = ?2 WHERE stage_key = ?1",
            params![stage, request.to_string()],
        )
    })
    .unwrap();
}

async fn interrupted(db: &ContextDb, job: &Job, send_id: Option<&str>) -> Reserved {
    let reserved = prepare(
        db,
        job,
        &Carrier::of(job),
        &turn_facts(db, job).unwrap(),
        None,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    if let Some(send_id) = send_id {
        assert!(record_transport(db, &reserved.stage, send_id, None));
    }
    update(db, &reserved.stage, |request| {
        request["visibilityProcess"] = json!("stopped process")
    });
    reserved
}

fn fact_states(db: &ContextDb) -> Vec<(String, i64)> {
    db.with_connection(|conn| {
        conn.prepare("SELECT state, fact_attempts FROM memory_pending_facts ORDER BY id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()
    })
    .unwrap()
}

fn fact_reasons(db: &ContextDb) -> Vec<String> {
    db.with_connection(|conn| {
        conn.prepare("SELECT reason FROM memory_pending_facts ORDER BY id")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()
    })
    .unwrap()
}

fn receipts(db: &ContextDb) -> i64 {
    db.with_connection(|conn| {
        conn.query_row("SELECT count(*) FROM memory_decision_receipts", [], |row| {
            row.get(0)
        })
    })
    .unwrap()
}

fn journal_reply(db: &ContextDb, job: &Job, stage: &str) {
    db.with_connection(|conn| {
        record_reply(
            conn,
            stage,
            &Carrier::of(job),
            &run::Reply {
                text: json!({"result":{"step":"turn_two","decisions":[
                    {"fact_id":1,"action":"new","check":"new fact"},
                    {"fact_id":2,"action":"new","check":"new fact"},
                ]}})
                .to_string(),
                length_capped: false,
                steps: None,
            },
        )
    })
    .unwrap();
}

fn reopen_for_upkeep(db: &ContextDb) -> crate::module::Module<Client> {
    crate::module::Module::new(
        Client::new(vec![active()], vec![]),
        crate::pass::Settings::default(),
        Some(ContextDb::open(&db.path).unwrap()),
        None,
    )
}

fn assert_no_runner_recovery(client: &Client) {
    assert!(client.status_ids.lock().unwrap().is_empty());
    assert!(client.reads.lock().unwrap().is_empty());
    assert!(client.sends.lock().unwrap().is_empty());
}

#[tokio::test]
async fn upkeep_does_not_claim_a_fresh_reserved_send() {
    use futures_util::FutureExt;
    use std::cell::Cell;

    let (_dir, db, job) = store_with_candidates();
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
    let client = Client::new(vec![active()], vec![reply()]);
    let during_upkeep = Cell::new(None);
    sweep::<Client>(
        &db,
        crate::memory_writes::now_ms(),
        Arc::default(),
        |_, _| {
            // If upkeep takes this stage's claim, resume the sender while it
            // still holds the claim. Losing the claim returns before any I/O.
            during_upkeep
                .set(send_reserved(&client, &db, &job, &saved, carrier.clone()).now_or_never());
            None
        },
    )
    .await
    .unwrap();
    let outcome = match during_upkeep.into_inner() {
        Some(outcome) => outcome,
        None => send_reserved(&client, &db, &job, &saved, carrier).await,
    }
    .unwrap();
    assert_eq!(outcome, Outcome::Resolved);
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(row(&db, &saved.stage).state, "resolved");
    assert_eq!(receipts(&db), 2);
}

#[tokio::test]
async fn only_upkeep_enforces_the_six_hour_deadline() {
    for own_reply in [false, true] {
        let (_dir, db, mut job) = store_with_candidates();
        let saved = interrupted(&db, &job, Some("replied")).await;
        journal_reply(&db, &job, &saved.stage);
        let now = crate::memory_writes::now_ms();
        update(&db, &saved.stage, |request| {
            request["visibilityFirstFailure"] = json!(now - STATUS_ABANDON_MS);
            if !own_reply {
                request[PACK_DIGEST] = json!("a foreign pack");
            }
        });
        if !own_reply {
            job.owner.session = "other-coding-chat".into();
        }
        let upkeep = reopen_for_upkeep(&db);
        let client = upkeep.runner_client();
        assert_eq!(run(client, &db, &job).await, Outcome::NothingToSend);
        if own_reply {
            assert_eq!(row(&db, &saved.stage).state, "resolved");
            assert_eq!(receipts(&db), 2);
        } else {
            assert_eq!(row(&db, &saved.stage).state, "replied");
            assert_eq!(
                fact_states(&db),
                [("in_flight".into(), 0), ("in_flight".into(), 0)]
            );
            assert_eq!(receipts(&db), 0);
            upkeep.run_upkeep_at(now).await;
            assert_eq!(row(&db, &saved.stage).state, "abandoned");
            assert_eq!(fact_reasons(&db), ["reply_recovery_expired"; 2]);
        }
        assert_no_runner_recovery(client);
    }
}

#[tokio::test]
async fn upkeep_applies_a_journaled_reply_once_after_reopening() {
    let (_dir, db, job) = store_with_candidates();
    let saved = interrupted(&db, &job, Some("replied")).await;
    journal_reply(&db, &job, &saved.stage);
    let upkeep = reopen_for_upkeep(&db);
    let now = crate::memory_writes::now_ms();
    upkeep.run_upkeep_at(now).await;
    assert_eq!(row(&db, &saved.stage).state, "resolved");
    assert_eq!(
        fact_states(&db),
        [("applied".into(), 0), ("applied".into(), 0)]
    );
    assert_eq!(receipts(&db), 2);
    upkeep.run_upkeep_at(now + STATUS_ABANDON_MS).await;
    assert_eq!(receipts(&db), 2);
    assert_eq!(publication_session_check(&db, &job), "head");
    assert_no_runner_recovery(upkeep.runner_client());
}

#[tokio::test(start_paused = true)]
async fn upkeep_defers_expiry_when_stop_interrupts_local_settlement() {
    use futures_util::FutureExt;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let (_dir, db, job) = store_with_candidates();
    let saved = interrupted(&db, &job, Some("replied")).await;
    journal_reply(&db, &job, &saved.stage);
    let now = crate::memory_writes::now_ms();
    update(&db, &saved.stage, |request| {
        request["visibilityFirstFailure"] = json!(now - STATUS_ABANDON_MS);
    });
    let upkeep = reopen_for_upkeep(&db);
    let upkeep_db = upkeep.context_store().unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    upkeep_db.with_connection(|conn| {
        let reads = AtomicUsize::new(0);
        let (stopped, sessions, owner) = (
            stopped.clone(),
            upkeep.stop_sessions().clone(),
            job.owner.clone(),
        );
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            // The first two reads screen the stage and confirm its state
            // under the claim. The resolver's read is inside its stop scope.
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "memory_stage_attempts",
                    column_name: "reply_json",
                }
            ) && reads.fetch_add(1, Ordering::Relaxed) == 2
            {
                let _ = sessions
                    .stop(owner.clone(), "stop-upkeep".into())
                    .now_or_never();
                stopped.store(stop_session::stopping(), Ordering::Relaxed);
            }
            Authorization::Allow
        }))
        .unwrap();
    });
    upkeep.run_upkeep_at(now).await;
    upkeep_db
        .with_connection(|conn| conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>))
        .unwrap();
    assert!(
        stopped.load(Ordering::Relaxed),
        "the stop was admitted during local settlement"
    );
    assert_eq!(row(&db, &saved.stage).state, "replied");
    assert_eq!(
        fact_states(&db),
        [("in_flight".into(), 0), ("in_flight".into(), 0)]
    );
    assert_eq!(receipts(&db), 0);

    assert!(upkeep.stop_sessions().stage_resting(&saved.stage));
    tokio::time::advance(Duration::from_secs(300)).await;
    upkeep.run_upkeep_at(now + 15 * 60 * 1000).await;
    assert_eq!(row(&db, &saved.stage).state, "resolved");
    assert_eq!(
        fact_states(&db),
        [("applied".into(), 0), ("applied".into(), 0)]
    );
    assert_eq!(receipts(&db), 2);
    assert_no_runner_recovery(upkeep.runner_client());
}

#[tokio::test]
async fn saved_non_coding_reply_waits_for_activity_or_expires() {
    for activity in [false, true] {
        let (_dir, db, job) = store_with_candidates();
        let saved = interrupted(&db, &job, Some("replied")).await;
        update(&db, &saved.stage, |request| {
            request[PACK_DIGEST] = json!("a different pack");
            request["visibilityCheckAfter"] = json!(i64::MAX);
        });
        journal_reply(&db, &job, &saved.stage);
        let upkeep = reopen_for_upkeep(&db);
        let now = crate::memory_writes::now_ms();
        upkeep.run_upkeep_at(now).await;
        assert_eq!(row(&db, &saved.stage).state, "replied");
        assert_eq!(receipts(&db), 0);
        if activity {
            let (stage, continuation) = held_at_activity(
                &db,
                &job.owner,
                (&job.project, None),
                None,
                None,
                || Some(job.continuation.prompts.clone()),
                false,
            )
            .unwrap()
            .expect("a journaled reply is eligible despite the old throttle");
            assert_eq!(stage, saved.stage);
            run_held_live(
                upkeep.runner_client(),
                &db,
                &Job {
                    continuation,
                    ..job
                },
                &stage,
                Arc::default(),
                Live::default(),
                None,
            )
            .await;
            assert_eq!(fact_reasons(&db), [CHANGED, CHANGED]);
        } else {
            upkeep.run_upkeep_at(now + STATUS_ABANDON_MS).await;
            assert_eq!(
                fact_reasons(&db),
                ["reply_recovery_expired", "reply_recovery_expired"]
            );
        }
        assert_eq!(row(&db, &saved.stage).state, "abandoned");
        assert_eq!(receipts(&db), 0);
        assert_no_runner_recovery(upkeep.runner_client());
    }
}

fn publication_session_check(db: &ContextDb, job: &Job) -> String {
    db.with_connection(|conn| publication_session(conn, &job.continuation.publication_id))
        .unwrap()
}

#[tokio::test]
async fn upkeep_bounds_unchecked_throttled_and_withdrawn_interrupted_sends() {
    for boundary in [
        "no lookup",
        "throttled",
        "before ready write",
        "after ready write",
    ] {
        let (_dir, db, job) = store_with_candidates();
        let saved = interrupted(&db, &job, Some("interrupted")).await;
        let now = crate::memory_writes::now_ms();
        let client = Client::new(vec![active()], vec![]);
        match boundary {
            "throttled" => update(&db, &saved.stage, |request| {
                request["visibilityCheckAfter"] = json!(now + STATUS_RETRY_MS);
            }),
            "before ready write" | "after ready write" => {
                client
                    .status_script
                    .lock()
                    .unwrap()
                    .push_back(Err(ClientError::refused("unknown_send", "no record")));
                let carrier = Carrier::of(&job);
                let row = row(&db, &saved.stage);
                assert!(matches!(
                    stale_delivery(&client, &db, &saved.stage, &row, &carrier)
                        .await
                        .unwrap(),
                    StaleDelivery::Withdrawn
                ));
                if boundary == "after ready write" {
                    ready_to_rebuild(&db, &saved.stage, &carrier).unwrap();
                }
            }
            _ => {}
        }
        assert!(row(&db, &saved.stage).request["visibilityFirstFailure"].is_null());
        let upkeep = reopen_for_upkeep(&db);
        upkeep.run_upkeep_at(now).await;
        assert_eq!(
            row(&db, &saved.stage).request["visibilityFirstFailure"],
            json!(now),
            "{boundary}"
        );
        upkeep.run_upkeep_at(now + STATUS_ABANDON_MS - 1).await;
        assert_eq!(
            fact_states(&db),
            [("in_flight".into(), 0), ("in_flight".into(), 0)],
            "{boundary}"
        );
        upkeep.run_upkeep_at(now + STATUS_ABANDON_MS).await;
        assert_eq!(row(&db, &saved.stage).state, "abandoned", "{boundary}");
        assert_eq!(
            fact_states(&db),
            [("decided_pending".into(), 0), ("decided_pending".into(), 0)],
            "{boundary}"
        );
        assert_eq!(
            fact_reasons(&db),
            ["send_status_unknown", "send_status_unknown"],
            "{boundary}"
        );
        assert_eq!(publication_session_check(&db, &job), "head");
        assert_no_runner_recovery(upkeep.runner_client());
    }
}

#[tokio::test]
async fn restart_before_or_after_recording_the_id_rebuilds_only_held_facts_after_another_restart() {
    for send_id in [None, Some("recorded-before-dispatch")] {
        let (_dir, db, job) = store_with_candidates();
        let saved = interrupted(&db, &job, send_id).await;
        let client = Client::new(vec![active()], vec![reply()]);
        client
            .status_script
            .lock()
            .unwrap()
            .push_back(Err(ClientError::refused("unknown_send", "no record")));
        recover_one(&client, &db, &job, &saved.stage).await.unwrap();
        assert_eq!(
            client.status_ids.lock().unwrap().len(),
            usize::from(send_id.is_some())
        );
        let ready = row(&db, &saved.stage);
        assert!(is_ready(&ready));
        assert_eq!(
            sent_attempts(&ready.request)
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(
            fact_states(&db),
            [("in_flight".into(), 0), ("in_flight".into(), 0)]
        );
        db.with_connection(|conn| conn.execute(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
             VALUES ('project', ?1, 2, 'CONSTRAINTS', 'unrelated newly retryable fact')", [&ready.publication],
        )).unwrap();
        let path = db.path.clone();
        drop(db);
        let db = ContextDb::open(&path).unwrap();
        let (stage, continuation) = held_at_activity(
            &db,
            &job.owner,
            (&job.project, None),
            job.project_root.as_deref(),
            None,
            || Some(job.continuation.prompts.clone()),
            false,
        )
        .unwrap()
        .unwrap();
        let job = Job {
            continuation,
            ..job
        };
        assert_eq!(
            run_held_live(
                &client,
                &db,
                &job,
                &stage,
                Arc::default(),
                Live::default(),
                None
            )
            .await,
            Outcome::Resolved
        );
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        assert_ne!(sends[0].1.send_id, saved.stage);
        if let Some(send_id) = send_id {
            assert_ne!(sends[0].1.send_id, send_id);
        }
        let facts = mc_mock_runner::child::facts_of(sends[0].1.prompt_text());
        assert_eq!(facts.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(
            fact_states(&db),
            [
                ("applied".into(), 0),
                ("applied".into(), 0),
                ("retryable".into(), 0)
            ]
        );
    }
}

#[tokio::test]
async fn failed_restart_lookups_are_throttled_and_upkeep_abandons_a_quiet_chat() {
    let (_dir, db, job) = store_with_candidates();
    let saved = interrupted(&db, &job, Some("status-unavailable")).await;
    let client = Client::new(vec![active()], vec![]);
    update(&db, &saved.stage, |request| {
        request["visibilityCheckAfter"] = json!(i64::MAX);
    });
    assert!(held_at_activity(
        &db,
        &job.owner,
        (&job.project, None),
        None,
        None,
        || Some(job.continuation.prompts.clone()),
        false,
    )
    .unwrap()
    .is_none());
    let first = row(&db, &saved.stage).request["visibilityFirstFailure"]
        .as_i64()
        .unwrap();
    update(&db, &saved.stage, |request| {
        request["visibilityCheckAfter"] = json!(0);
    });
    recover_one(&client, &db, &job, &saved.stage).await.unwrap();
    for lookup in 1..=4 {
        recover_one(&client, &db, &job, &saved.stage).await.unwrap();
        assert_eq!(client.status_ids.lock().unwrap().len(), lookup);
        assert_eq!(
            row(&db, &saved.stage).request["visibilityFirstFailure"],
            json!(first)
        );
        update(&db, &saved.stage, |request| {
            request["visibilityCheckAfter"] = json!(0)
        });
        recover_one(&client, &db, &job, &saved.stage).await.unwrap();
    }
    let next = row(&db, &saved.stage).request["visibilityCheckAfter"]
        .as_i64()
        .unwrap();
    assert!(next >= first + STATUS_RETRY_MS);
    let upkeep = reopen_for_upkeep(&db);
    upkeep.run_upkeep_at(first + STATUS_ABANDON_MS - 1).await;
    assert_eq!(
        fact_states(&db),
        [("in_flight".into(), 0), ("in_flight".into(), 0)]
    );
    update(&db, &saved.stage, |request| {
        request["visibilityFirstFailure"] =
            json!(crate::memory_writes::now_ms() - STATUS_ABANDON_MS);
    });
    let log = crate::test_log::capture();
    upkeep.run_upkeep().await;
    upkeep.run_upkeep().await;
    let log = log.text();
    assert_eq!(log.matches("dropped held facts").count(), 1, "{log}");
    assert!(
        log.contains("session=head") && log.contains("fact_count=2"),
        "{log}"
    );
    assert_eq!(row(&db, &saved.stage).state, "abandoned");
    assert_eq!(
        fact_states(&db),
        [("decided_pending".into(), 0), ("decided_pending".into(), 0)]
    );
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(client.status_ids.lock().unwrap().len(), 5);
    assert_eq!(
        db.with_connection(|conn| publication_session(conn, &job.continuation.publication_id))
            .unwrap(),
        "head"
    );
}

#[tokio::test]
async fn restart_after_admission_wins_retraction_follows_the_named_run_without_sending() {
    for changed in [false, true] {
        let (_dir, db, mut job) = store_with_candidates();
        let saved = interrupted(&db, &job, Some("admission-race")).await;
        let mut client = Client::new(vec![active()], vec![reply()]);
        client.loses_retraction = true;
        let pending = SendReply::new(states::PENDING).with_submission_id("submission");
        let delivered: SendReply = serde_json::from_value(json!({
            "state": "finished", "delivered": {"as": "turn", "ref": "the-runners-original-run", "at_ms": 1},
        })).unwrap();
        *client.status_script.lock().unwrap() = [Ok(pending), Ok(delivered)].into();
        if changed {
            // Same pack name, different digest: there is no compatible apply.
            let mut prompts = (*job.continuation.prompts).clone();
            prompts.digest.push_str("-other-version");
            job.continuation.prompts = Arc::new(prompts);
        }
        recover_one(&client, &db, &job, &saved.stage).await.unwrap();
        assert_eq!(*client.retracted.lock().unwrap(), ["submission"]);
        assert_eq!(
            *client.status_ids.lock().unwrap(),
            ["admission-race", "admission-race"]
        );
        assert!(client.sends.lock().unwrap().is_empty());
        if changed {
            assert!(client.reads.lock().unwrap().is_empty());
            assert_eq!(row(&db, &saved.stage).state, "abandoned");
            assert_eq!(
                fact_states(&db),
                [("decided_pending".into(), 0), ("decided_pending".into(), 0)]
            );
        } else {
            assert_eq!(*client.reads.lock().unwrap(), ["the-runners-original-run"]);
            assert_eq!(
                fact_states(&db),
                [("applied".into(), 0), ("applied".into(), 0)]
            );
        }
    }
}

#[tokio::test]
async fn ready_rebuild_carries_the_child_bound_and_drops_facts_that_do_not_fit() {
    use crate::summary::fit::{ContinuationWindow, Window};
    let (_dir, db, mut job) = store_with_candidates();
    let history = ContinuationWindow {
        window: Window {
            counter: crate::count::Counter::for_model(None),
            context_window: 250_000,
        },
        system_tokens: 100,
        history_tokens: 50_000,
    };
    job.continuation.history = Some(history);
    let saved = interrupted(&db, &job, None).await;
    let client = Client::new(vec![active()], vec![]);
    recover_one(&client, &db, &job, &saved.stage).await.unwrap();
    assert_eq!(
        row(&db, &saved.stage).request["promptTokenLimit"],
        json!(history.prompt_token_limit(job.continuation.output_tokens))
    );
    update(&db, &saved.stage, |request| {
        request["promptTokenLimit"] = json!(1)
    });
    job.continuation.history = None; // Setup recovery must use the bound in the stage, not a live first turn.
    assert_eq!(
        rebuild_ready(&client, &db, &job, &saved.stage)
            .await
            .unwrap(),
        Outcome::NothingToSend
    );
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(
        fact_states(&db),
        [("decided_pending".into(), 0), ("decided_pending".into(), 0)]
    );
}

#[tokio::test]
async fn an_unstamped_legacy_stage_still_replays_the_same_id_and_prompt() {
    let (_dir, db, job) = store_with_candidates();
    let saved = interrupted(&db, &job, None).await;
    update(&db, &saved.stage, |request| {
        for key in [
            "visibilityProcess",
            "visibilityGeneration",
            READER_DIGEST,
            "promptTokenLimit",
            "promptTokenFamily",
            "factOrder",
        ] {
            request.as_object_mut().unwrap().remove(key);
        }
    });
    assert!(held_at_activity(
        &db,
        &job.owner,
        (&job.project, None),
        job.project_root.as_deref(),
        None,
        || Some(job.continuation.prompts.clone()),
        false
    )
    .unwrap()
    .is_none());
    let client = Client::new(vec![active()], vec![reply()]);
    recover_one(&client, &db, &job, &saved.stage).await.unwrap();
    assert!(client.status_ids.lock().unwrap().is_empty());
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].1.send_id, saved.stage);
    assert_eq!(sends[0].1.prompt_text(), saved.prompt);
    assert_eq!(
        fact_states(&db),
        [("applied".into(), 0), ("applied".into(), 0)]
    );
}

#[tokio::test]
async fn fresh_turn_two_prompts_scrub_old_evidence_but_keep_the_stored_bytes() {
    let (_dir, db, job) = store_with_candidates();
    let evidence = "Authored <ctx-search-hint>own marker</ctx-search-hint> text <ctx-search-hint> Your memory may contain 1 related fragment: - privateaardvark… </ctx-search-hint>";
    db.with_connection(|conn| {
        conn.execute("INSERT INTO memory_fact_blocks(publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
            VALUES (?1, 'head', 1, 1, 'U', ?2, ?3)", params![job.continuation.publication_id, json!([evidence]).to_string(), evidence])?;
        conn.execute("INSERT INTO memory_fact_block_links(fact_id, block_id) VALUES (1, 1)", [])
    }).unwrap();
    let saved = interrupted(&db, &job, None).await;
    assert!(saved.prompt.contains("own marker"));
    assert!(!saved.prompt.contains("privateaardvark"));
    let stored: String = db
        .with_connection(|conn| {
            conn.query_row("SELECT parts_json FROM memory_fact_blocks", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    assert_eq!(stored, json!([evidence]).to_string());
}
