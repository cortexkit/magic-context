use super::*;

#[path = "user_commands_wrapup_history_tests.rs"]
mod history;

pub(super) fn ready() -> (Session, Client, Settings) {
    let (mut session, client, settings) = super::ready();
    session.index = Default::default();
    session.queued.clear();
    session.features.summarizer = true;
    session.conditions.last_prompt_tokens = Some(100);
    session.index.extend((1..=24).map(|ordinal| {
        Entry::new(
            ordinal,
            format!("m{ordinal}"),
            if [1, 5, 23].contains(&ordinal) {
                Role::User
            } else {
                Role::Assistant
            },
            ordinal,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "a".repeat(400).into(),
                },
            )],
        )
    }));
    (session, client, settings)
}

pub(super) fn request(session: &Session, keep: Option<u64>) -> wire::ModulePreviewRequest {
    let mut request = preview_request(session, "wrapup");
    if let Some(keep) = keep {
        request.args.insert("messages_to_keep".into(), json!(keep));
    }
    request
}

pub(super) async fn preview_keep(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    keep: Option<u64>,
) -> wire::Preview {
    let request = request(session, keep);
    let body = serde_json::to_vec(&json!({"method":"commands.preview", "params":request})).unwrap();
    let decoded = commands::decode(&body).unwrap().unwrap();
    serde_json::from_value(
        commands::execute(Some(session), client, settings, decoded)
            .await
            .unwrap(),
    )
    .unwrap()
}

pub(super) async fn preview_state_samples() -> Vec<(&'static str, wire::Preview)> {
    use crate::summary::account_wait::TEST_NOW_MS;

    const NOW_MS: i64 = 1_800_000_000_000;
    const WAIT_MS: i64 = 60_000;

    TEST_NOW_MS
        .scope(NOW_MS, async {
            let cases = [
                ("wrapup-preview-building.json", "building", None, None),
                (
                    "wrapup-preview-paused-account-wait.json",
                    "paused",
                    Some(run::SummaryError::AccountWait(wait_until(NOW_MS + WAIT_MS))),
                    Some(WAIT_MS),
                ),
                (
                    "wrapup-preview-paused-failed-run.json",
                    "paused",
                    Some(run::SummaryError::Failed("provider failed".into())),
                    None,
                ),
            ];
            let mut samples = Vec::new();
            for (name, state, error, wait_ms) in cases {
                let (mut session, client, settings) = ready();
                schedule(&mut session, &client, &settings, 20).await;
                assert!(session.pending_wrapup_summary(&settings).is_some());
                if let Some(error) = error {
                    session
                        .summary_finished(&client, &settings, Err(error), NOW_MS)
                        .await;
                }
                let preview = preview_keep(&mut session, &client, &settings, None).await;
                assert!(preview.available, "{name}: {preview:?}");
                let facts = preview.facts.as_ref().unwrap();
                assert_eq!(facts.len(), 4 + usize::from(wait_ms.is_some()), "{name}");
                assert_eq!(facts[3].label, "Summarizer");
                assert_eq!(facts[3].data.state.as_deref(), Some(state), "{name}");
                if let Some(wait_ms) = wait_ms {
                    assert_eq!(facts[4].label, "Waits for");
                    assert_eq!(facts[4].data.unit.as_deref(), Some("duration"));
                    assert_eq!(facts[4].data.value, Some(wait_ms as f64));
                }
                samples.push((name, preview));
            }
            samples
        })
        .await
}

#[tokio::test]
async fn wrapup_preview_counts_raw_messages_and_tokens_without_mutating() {
    let (mut session, client, settings) = ready();
    let before = session.durable();
    let p = preview_keep(&mut session, &client, &settings, None).await;
    assert!(p.available, "{p:?}");
    let facts = p.facts.as_ref().unwrap();
    assert_eq!(facts[0].data.value, Some(4.0));
    assert_eq!(facts[1].data.value, Some(400.0));
    assert_eq!(facts[2].data.value, Some(20.0));
    assert_eq!(facts.len(), 4);
    assert_eq!(facts[3].label, "Summarizer");
    assert_eq!(facts[3].data.state.as_deref(), Some("ready"));
    assert!(p.effect.as_ref().unwrap().contains("next rebuild"));
    assert!(p.effect.as_ref().unwrap().contains("flush"));
    assert!(p.effect.as_ref().unwrap().contains("model runs"));
    assert_eq!(before, session.durable());
    assert!(client.reads.lock().unwrap().is_empty());
    assert!(client.offered.lock().unwrap().is_empty());
    let zero = preview_keep(&mut session, &client, &settings, Some(0)).await;
    assert_eq!(zero.facts.unwrap()[0].data.value, Some(24.0));
}

#[tokio::test]
async fn wrapup_unavailable_empty_within_keep_and_no_summarizer() {
    for (case, reason) in [
        ("empty", "nothing_to_summarize"),
        ("keep", "within_keep"),
        ("disabled", "summarizer_disabled"),
        ("snap", "no_safe_boundary"),
    ] {
        let (mut session, client, settings) = ready();
        if case == "empty" {
            session.index = Default::default();
        }
        if case == "disabled" {
            session.features.summarizer = false;
        }
        let keep = match case {
            "keep" => Some(24),
            "snap" => Some(22),
            _ => Some(0),
        };
        let p = preview_keep(&mut session, &client, &settings, keep).await;
        assert!(!p.available, "{p:?}");
        assert_eq!(p.reason.as_deref(), Some(reason));
    }
}

#[tokio::test]
async fn wrapup_run_starts_one_requested_range_and_replays_request() {
    let (mut session, client, settings) = ready();
    let p = preview_keep(&mut session, &client, &settings, Some(2)).await;
    let r = wire::ModuleRunRequest::new(request(&session, Some(2)), p.version, "wrapup-once");
    let answer = session.command_run(&client, &settings, &r).await.unwrap();
    assert_eq!(answer.outcome, "scheduled");
    let run = session
        .summary_due(&settings)
        .expect("manual run below pressure threshold");
    assert_eq!((run.from, run.until), (1, 23));
    assert!(
        session.summary_due(&settings).is_none(),
        "one concurrent run"
    );
    assert_eq!(
        session.command_run(&client, &settings, &r).await.unwrap(),
        answer
    );
    assert!(session.summary_due(&settings).is_none());
    assert!(
        client.offered.lock().unwrap().is_empty(),
        "wrapup never rebuilds"
    );
}

#[tokio::test]
async fn wrapup_preview_stales_on_summary_running_wait_or_pending_target_changes() {
    for change in ["summary", "running", "wait", "target"] {
        let (mut session, client, settings) = ready();
        let p = preview_keep(&mut session, &client, &settings, Some(0)).await;
        let r = wire::ModuleRunRequest::new(request(&session, Some(0)), p.version, change);
        match change {
            "summary" => {
                session.summaries.edit();
            }
            "wait" => {
                session.account_refused(wait_until(crate::summary::account_wait::now_ms() + 60_000))
            }
            "target" => {
                session.wrapup_target = Some(crate::session::wrapup::Target {
                    until: 23,
                    last_mid: "m22".into(),
                    switch: false,
                    host: false,
                })
            }
            _ => session.summarizing = true,
        }
        assert_eq!(
            session
                .command_run(&client, &settings, &r)
                .await
                .unwrap()
                .outcome,
            "preview_stale"
        );
    }
}

#[tokio::test]
async fn wrapup_running_summary_waits_and_new_command_replaces_target() {
    let (mut session, client, settings) = ready();
    session.summarizing = true;
    let p = preview_keep(&mut session, &client, &settings, Some(0)).await;
    assert!(p.available);
    assert_eq!(p.facts.as_ref().unwrap()[3].label, "Summarizer");
    assert_eq!(
        p.facts.as_ref().unwrap()[3].data.state.as_deref(),
        Some("building")
    );
    let r = wire::ModuleRunRequest::new(request(&session, Some(0)), p.version, "while-running");
    assert_eq!(
        session
            .command_run(&client, &settings, &r)
            .await
            .unwrap()
            .outcome,
        "scheduled"
    );
    assert!(session.summary_due(&settings).is_none());
    let p = preview_keep(&mut session, &client, &settings, Some(2)).await;
    let r = wire::ModuleRunRequest::new(request(&session, Some(2)), p.version, "replacement");
    assert_eq!(
        session
            .command_run(&client, &settings, &r)
            .await
            .unwrap()
            .outcome,
        "scheduled"
    );
    session.summarizing = false;
    assert_eq!(session.summary_due(&settings).unwrap().until, 23);
}

pub(super) async fn schedule(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    keep: u64,
) -> wire::ModuleRunRequest {
    let p = preview_keep(session, client, settings, Some(keep)).await;
    let r = wire::ModuleRunRequest::new(request(session, Some(keep)), p.version, "drain");
    assert_eq!(
        session
            .command_run(client, settings, &r)
            .await
            .unwrap()
            .outcome,
        "scheduled"
    );
    r
}

pub(super) async fn publish(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    from: u64,
    until: u64,
) {
    let result = publication(session, from, until);
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    session
        .summary_finished(client, settings, Ok(Some(result)), 100)
        .await;
}

fn publication(session: &Session, from: u64, until: u64) -> run::Summarized {
    let compartment = serde_json::from_value(json!({
        "sequence": session.summaries.len(), "start_message": from, "end_message": until - 1,
        "start_message_id": format!("m{from}"), "end_message_id": format!("m{}", until - 1),
        "title": "Earlier work", "content": "A summary of the earlier work.", "p1": "Earlier work."
    }))
    .unwrap();
    let source = run::PublicationSource::new(from, until, session.index.entries());
    run::Summarized {
        telemetry: None,
        validated: crate::summary::validate::ValidatedChunk {
            compartments: vec![compartment],
            ..Default::default()
        },
        source,
        publication: None,
        continuation: None,
    }
}

#[tokio::test]
async fn historian_failure_records_the_session_time_and_advances_both_counts() {
    let (mut session, client, settings) = ready();
    session.app.failures = 3;
    for (ordinal, failure_at_ms, error, streak) in [
        (25, 1_700_000_000_000, "summary timed out", 1),
        (26, 1_700_000_001_000, "summary connection lost", 2),
    ] {
        session.index.extend([Entry::new(
            ordinal,
            format!("m{ordinal}"),
            Role::User,
            failure_at_ms,
            vec![],
        )]);
        session
            .summary_finished(&client, &settings, Err(error.to_owned().into()), -1)
            .await;
        let meta = session.app_snapshot().meta;
        assert_eq!(meta["historian_failure_count"], 3 + streak);
        assert_eq!(meta["historian_failures_since_success"], streak);
        assert_eq!(meta["historian_last_error"], error);
        assert_eq!(meta["historian_last_error_at_ms"], failure_at_ms);
    }
}

fn seed_historian_failure(session: &mut Session) {
    session.app.failures = 3;
    session.app.failures_since_success = 2;
    session.app.last_error = Some("summary timed out".into());
    session.app.last_error_at_ms = Some(80);
}

fn assert_historian_failure_history(session: &mut Session, streak: u64, count: usize) {
    let meta = session.app_snapshot().meta;
    assert_eq!(meta["compartment_count"], count);
    assert_eq!(meta["historian_failure_count"], 3);
    assert_eq!(meta["historian_failures_since_success"], streak);
    assert_eq!(meta["historian_last_error"], "summary timed out");
    assert_eq!(meta["historian_last_error_at_ms"], 80);
}

#[tokio::test]
async fn historian_failure_streak_resets_only_after_a_summary_is_stored() {
    let (mut session, client, settings) = ready();
    let (_dir, db) = block_summary_store();
    unblock_summary_store(&db);
    session.db = Some(db.clone());
    seed_historian_failure(&mut session);

    publish(&mut session, &client, &settings, 1, 5).await;

    let stored: u64 = db
        .with_connection(|conn| {
            conn.query_row("SELECT COUNT(*) FROM compartments", [], |row| {
                crate::store::read_unsigned(row, 0)
            })
        })
        .unwrap();
    assert_eq!(stored, 1);
    assert!(session.summary_unshown);
    assert_historian_failure_history(&mut session, 0, 1);
}

#[tokio::test]
async fn historian_failure_streak_survives_runs_that_publish_nothing() {
    let (mut session, client, settings) = ready();
    seed_historian_failure(&mut session);
    let mut empty = publication(&session, 1, 5);
    empty.validated.compartments.clear();
    let now = crate::summary::account_wait::now_ms();
    for result in [
        Ok(None),
        Ok(Some(empty)),
        Err(run::SummaryError::AccountWait(wait_until(now + 60_000))),
    ] {
        session
            .summary_finished(&client, &settings, result, now)
            .await;
        assert_historian_failure_history(&mut session, 2, 0);
    }
}

#[tokio::test]
async fn fresh_publication_checks_the_runner_before_storing_coverage() {
    use crate::summary::chunk::PrintedBlock;
    use crate::summary::two_pass::turn_one::{self, Publication, SendInput};
    use crate::summary::validate::{FactCandidate, FactSourceRange};
    for changed in [true, false] {
        let (mut session, client, settings) = ready();
        let (_dir, db) = block_summary_store();
        unblock_summary_store(&db);
        session.db = Some(db.clone());
        let mut result = publication(&session, 1, 5);
        let send = db
            .with_connection(|conn| {
                turn_one::allocate(
                    conn,
                    &SendInput {
                        project: "test-project",
                        session: &session.key.session,
                        harness: &session.key.harness,
                        carrier: "ck-mc:test",
                        chunk: (1, 4),
                        model: json!({}),
                        child: "child",
                        shape: &crate::summary::two_pass::turn_one::Shape::default(),
                    },
                    1,
                )
            })
            .unwrap();
        result.publication = Some(Publication {
            send,
            project: "test-project".into(),
            session: session.key.session.clone(),
            blocks: vec![PrintedBlock {
                role: "A".into(),
                start: 2,
                end: 2,
                parts: vec!["original answer".into()],
                text_end: 30,
            }],
            candidates: vec![FactCandidate {
                category: "CONSTRAINTS".into(),
                content: "Original fact".into(),
                origin_compartment_index: None,
                source_ranges: vec![FactSourceRange { start: 2, end: 2 }],
            }],
        });
        let cut = session.cut_ordinal();
        let mut entries = session.index.entries().to_vec();
        if changed {
            // The session has not received the edit notice, and the range's
            // start and end message IDs are unchanged.
            entries[1] = Entry::new(
                2,
                "m2",
                Role::Assistant,
                2,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "rewritten answer".into(),
                    },
                )],
            );
        }
        *client.entries.lock().unwrap() = entries;
        session
            .summary_finished(&client, &settings, Ok(Some(result)), 100)
            .await;
        let rows: i64 = db
            .with_connection(|conn| {
                conn.query_row("SELECT COUNT(*) FROM compartments", [], |row| {
                    crate::store::read_unsigned(row, 0)
                })
            })
            .unwrap();
        assert_eq!(
            rows,
            i64::from(!changed),
            "stale history must never reach SQLite"
        );
        let facts: i64 = db
            .with_connection(|conn| {
                conn.query_row("SELECT COUNT(*) FROM memory_pending_facts", [], |row| {
                    row.get(0)
                })
            })
            .unwrap();
        assert_eq!(
            facts,
            i64::from(!changed),
            "facts must settle with their coverage"
        );
        assert_eq!(session.summaries.len(), usize::from(!changed));
        assert!(!session.has_pending_publication());
        if changed {
            assert_eq!(session.cut_ordinal(), cut);
        }
    }
}

#[tokio::test]
async fn fresh_publication_holds_when_it_cannot_read_the_runner() {
    let (mut session, client, settings) = ready();
    let (_dir, db) = block_summary_store();
    unblock_summary_store(&db);
    session.db = Some(db.clone());
    seed_historian_failure(&mut session);
    let result = publication(&session, 1, 5);
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(crate::client::ClientError::refused(
            "unknown_session",
            "read unavailable",
        )));
    let log = crate::test_log::capture();
    session
        .summary_finished(&client, &settings, Ok(Some(result)), 100)
        .await;
    crate::reads::test_support::assert_one_failure(
        &log.text(),
        "publication_check",
        "unknown_session",
        "permanent",
    );
    drop(log);
    assert!(session.has_pending_publication());
    assert!(session.summaries.is_empty());
    assert_historian_failure_history(&mut session, 2, 0);
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    session.retry_summary_publication(&client, 200).await;
    assert!(!session.has_pending_publication());
    assert_historian_failure_history(&mut session, 0, 1);
}

#[tokio::test(start_paused = true)]
async fn failed_summary_publication_is_not_counted_until_the_result_is_given_up() {
    for changed in [false, true] {
        let (mut session, client, settings) = ready();
        let (_dir, db) = block_summary_store();
        session.db = Some(db.clone());
        *client.entries.lock().unwrap() = session.index.entries().to_vec();
        publish(&mut session, &client, &settings, 1, 5).await;
        assert_eq!(session.app.failures, 0);
        assert_eq!(session.no_progress, None);
        assert!(session.summaries.is_empty());
        assert!(session.has_pending_publication());
        assert!(session.summary_due(&settings).is_none());

        if changed {
            // Change an interior message without changing either endpoint
            // or giving the worker a notice about that edit yet.
            let mut entries = client.entries.lock().unwrap();
            entries[1] = Entry::new(
                2,
                "m2",
                Role::Assistant,
                2,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "rewritten answer".into(),
                    },
                )],
            );
        }
        unblock_summary_store(&db);
        session.retry_summary_publication(&client, 200).await;
        session.retry_summary_publication(&client, 201).await;
        assert!(!session.has_pending_publication());
        assert_eq!(session.app.failures, u64::from(changed));
        assert_eq!(session.app.failures_since_success, u64::from(changed));
        assert_eq!(session.app.last_error_at_ms, changed.then_some(24));
        assert_eq!(session.no_progress, None);
        assert_eq!(session.summaries.len(), usize::from(!changed));
        let rows: i64 = db
            .with_connection(|conn| {
                conn.query_row("SELECT COUNT(*) FROM compartments", [], |row| {
                    crate::store::read_unsigned(row, 0)
                })
            })
            .unwrap();
        assert_eq!(rows, i64::from(!changed));
    }
}

#[tokio::test(start_paused = true)]
async fn a_brief_publication_failure_recovers_in_the_same_job() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (mut session, client, settings) = ready();
    let (_dir, db) = block_summary_store();
    session.db = Some(db.clone());
    let attempts = Arc::new(AtomicUsize::new(0));
    db.with_connection(|conn| {
        let attempts = Arc::clone(&attempts);
        conn.update_hook(Some(
            move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                if table == "blocked_summary_attempt" {
                    attempts.fetch_add(1, Ordering::Relaxed);
                }
            },
        ))
        .unwrap();
    });
    {
        let mut job = std::pin::pin!(publish(&mut session, &client, &settings, 1, 5));
        assert!(futures_util::poll!(&mut job).is_pending());
        // The trigger reports the insert before SQLite rolls it back. Keep
        // the failure armed until the same job has reached its retry timer.
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        unblock_summary_store(&db);
        job.await;
    }
    assert!(!session.has_pending_publication());
    assert_eq!(session.app.failures, 0);
    assert_eq!(session.summaries.len(), 1);
    assert!(!client.reads.lock().unwrap().is_empty());
}

fn block_summary_store() -> (tempfile::TempDir, std::sync::Arc<ContextDb>) {
    let dir = tempfile::tempdir().unwrap();
    let db =
        std::sync::Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TEMP TABLE blocked_summary_attempt (seen INTEGER);
             CREATE TEMP TRIGGER block_summary BEFORE INSERT ON compartments
             BEGIN
                 INSERT INTO blocked_summary_attempt VALUES (1);
                 SELECT RAISE(ABORT, 'injected storage failure');
             END;",
        )
    })
    .unwrap();
    (dir, db)
}

fn unblock_summary_store(db: &ContextDb) {
    db.with_connection(|conn| conn.execute_batch("DROP TRIGGER block_summary"))
        .unwrap();
}

#[tokio::test]
async fn wrapup_drains_capped_runs_past_quota_to_anchored_target_without_rebuild() {
    let (mut session, client, settings) = ready();
    session.conditions.context_window = 1_000;
    session.conditions.output_reserve = 0;
    session.drain.spent = u64::MAX / 2;
    session.drain.window_started_at = session.clock();
    schedule(&mut session, &client, &settings, 0).await;
    // Later messages do not move the target approved by the person.
    session.index.extend(vec![text(25, "arrived later")]);
    let mut runs = 0;
    let mut through = 0;
    while let Some(run) = session.pending_wrapup_summary(&settings) {
        runs += 1;
        assert!(runs < 25, "drain must make progress");
        assert_eq!(run.from, through + 1);
        assert!(run.until <= 25);
        assert_eq!(run.force_keep_last_compartment, run.until == 25);
        through = run.until - 1;
        publish(&mut session, &client, &settings, run.from, run.until).await;
    }
    assert!(runs > 1, "per-run cap still applies");
    assert_eq!(through, 24);
    assert!(session.durable().wrapup_target.is_none());
    assert!(session.summary_unshown);
    assert!(client.offered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wrapup_target_answer_and_progress_survive_restart_and_revert_cancels_target() {
    let (mut session, client, settings) = ready();
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
    session.set_store(Some(store.clone()));
    let r = schedule(&mut session, &client, &settings, 2).await;
    let saved = store.load(&session.key).unwrap();
    assert_eq!(saved.wrapup_target.as_ref().unwrap().until, 23);
    let (mut restored, client, _) = ready();
    restored.restore(saved);
    restored.index_ready = true;
    assert_eq!(
        restored
            .command_run(&client, &settings, &r)
            .await
            .unwrap()
            .outcome,
        "scheduled"
    );
    let status = summarizer_row(&mut restored, crate::summary::account_wait::now_ms());
    assert_eq!(status["wrapup"]["total_messages"], 22);
    assert_eq!(status["wrapup"]["done_messages"], 0);
    let mut replacement = text(22, "different history");
    replacement.mid = "replaced-22".into();
    restored.index.extend(vec![replacement]);
    assert!(restored.pending_wrapup_summary(&settings).is_none());
    assert!(restored.durable().wrapup_target.is_none());
}

#[tokio::test]
async fn wrapup_waits_for_account_and_failures_pause_without_losing_target() {
    use crate::summary::account_wait::{AccountWait, SendKind};
    let (mut session, client, settings) = ready();
    schedule(&mut session, &client, &settings, 0).await;
    let run = session.pending_wrapup_summary(&settings).unwrap();
    let now = crate::summary::account_wait::now_ms();
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::AccountWait(AccountWait {
                at_ms: now,
                until_ms: now + 60_000,
                code: "account_limit_exhausted".into(),
                send: SendKind::TurnOne,
                refusal: None,
                cause: crate::summary::account_wait::Cause::AccountLimit,
                person_ending: None,
                no_model: None,
                spend_limit: None,
            })),
            now,
        )
        .await;
    assert!(session.pending_wrapup_summary(&settings).is_none());
    let p = preview_keep(&mut session, &client, &settings, Some(0)).await;
    assert!(p.available);
    assert_eq!(
        p.facts.as_ref().unwrap()[3].data.state.as_deref(),
        Some("paused")
    );
    session.account_wait.as_mut().unwrap().refusal.until_ms = now - 1;
    let resumed = session.pending_wrapup_summary(&settings).unwrap();
    assert_eq!((resumed.from, resumed.until), (run.from, run.until));
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::Failed("provider failed".into())),
            now,
        )
        .await;
    assert!(session.pending_wrapup_summary(&settings).is_none());
    assert!(session.durable().wrapup_target.is_some());
    let p = preview_keep(&mut session, &client, &settings, Some(0)).await;
    assert_eq!(
        p.facts.as_ref().unwrap()[3].data.state.as_deref(),
        Some("paused")
    );
}

fn wait_until(until_ms: i64) -> crate::summary::account_wait::AccountWait {
    crate::summary::account_wait::AccountWait {
        at_ms: crate::summary::account_wait::now_ms(),
        until_ms,
        code: "account_limit_exhausted".into(),
        send: crate::summary::account_wait::SendKind::TurnOne,
        refusal: None,
        cause: crate::summary::account_wait::Cause::AccountLimit,
        person_ending: None,
        no_model: None,
        spend_limit: None,
    }
}

fn summarizer_row(session: &mut Session, now: i64) -> Value {
    session.settle_wrapup_status();
    session.app_update();
    session.app_refresh_summarizer_checkpoint();
    session.summarizer_projection().row(now)["summarizer"].clone()
}

#[tokio::test(start_paused = true)]
async fn summarizer_charged_wait_keeps_the_drain_window_spent() {
    use crate::summary::account_wait::TEST_NOW_MS;
    use crate::summary::drain::Usage;

    for charged in [false, true] {
        let (mut session, client, settings) = ready();
        session.index_ready = true;
        let now = 1_800_000_000_000_i64;
        let clock = session.clock();
        let usage = |at| Usage {
            now: at,
            percentage: 50.0,
            threshold: 65.0,
            force: false,
            usable: 100_000,
            per_run_cap: 30_000,
        };
        let mut wait = wait_until(now + 30_000);
        wait.at_ms = now;
        let result = if charged {
            Err(run::SummaryError::PaidThenWait {
                error: "the summarizer reached a wait after using the model".into(),
                wait,
            })
        } else {
            Err(run::SummaryError::NeverRan(wait))
        };
        TEST_NOW_MS
            .scope(now, async {
                session.begin_summary(&settings, 1, 5, false, false);
                session.reservation = Some(session.drain.reserve(&usage(clock), 30_000).unwrap());
                session
                    .summary_finished(&client, &settings, result, now)
                    .await;
            })
            .await;

        let later = clock + 120_000;
        assert!(!session.drain.in_failure_backoff(later));
        assert!(
            !TEST_NOW_MS
                .scope(now + 31_000, async { session.summaries_wait_for_account() })
                .await
        );
        assert_eq!(session.drain.spent, if charged { 30_000 } else { 0 });
        assert_eq!(session.drain.exhausted(&usage(later)), charged);
        let next = session.drain.clone().reserve(&usage(later), 30_000);
        assert_eq!(
            next.map(|reservation| reservation.tokens),
            (!charged).then_some(30_000)
        );
        let after_window = session
            .drain
            .clone()
            .reserve(&usage(clock + 10 * 60_000 + 1), 30_000);
        assert_eq!(
            after_window.map(|reservation| reservation.tokens),
            Some(30_000)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn summarizer_omits_live_counts_when_the_index_refresh_fails() {
    let (mut session, _, _) = ready();
    session.index_ready = true;
    let before = summarizer_row(&mut session, 100_000);
    assert_eq!(before["unsummarized_messages"], 24);
    assert_eq!(before["unsummarized_tokens"], 2400);

    session.index.extend([text(25, &"a".repeat(400))]);
    session.index_ready = false;
    let after = summarizer_row(&mut session, 100_000);
    assert!(after.get("unsummarized_messages").is_none());
    assert!(after.get("unsummarized_tokens").is_none());
    let checkpoint = session.durable().summarizer_status.unwrap();
    assert_eq!(checkpoint.unsummarized_messages, Some(24));
    assert_eq!(checkpoint.unsummarized_tokens, Some(2400));

    session.index_ready = true;
    let refreshed = summarizer_row(&mut session, 100_000);
    assert_eq!(refreshed["unsummarized_messages"], 25);
    assert_eq!(refreshed["unsummarized_tokens"], 2500);
}

#[tokio::test(start_paused = true)]
async fn summarizer_status_counts_each_published_wrapup_run_and_matches_the_preview() {
    let (mut session, client, settings) = ready();
    session.conditions.context_window = 1_000;
    session.conditions.output_reserve = 0;
    session.index_ready = true;
    let now = 100_000;
    let preview = preview_keep(&mut session, &client, &settings, Some(0)).await;
    let facts = preview.facts.unwrap();
    let idle = summarizer_row(&mut session, now);
    assert_eq!(idle["state"], "idle");
    assert_eq!(idle["unsummarized_messages"].as_f64(), facts[0].data.value);
    assert_eq!(idle["unsummarized_tokens"].as_f64(), facts[1].data.value);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(now, async {
            schedule(&mut session, &client, &settings, 0).await;
            session.index.extend([text(25, "arrived after acceptance")]);
            let accepted = summarizer_row(&mut session, now);
            assert_eq!(
                accepted["wrapup"],
                json!({"started_ms":now,"total_messages":24,"done_messages":0,"runs_done":0})
            );
            let mut runs_done = 0;
            let mut through = 0;
            while let Some(run) = session.pending_wrapup_summary(&settings) {
                let running = summarizer_row(&mut session, now);
                assert_eq!(running["state"], "running");
                assert_eq!(running["wrapup"]["done_messages"], through);
                assert_eq!(running["wrapup"]["runs_done"], runs_done);
                runs_done += 1;
                assert!(runs_done <= 24);
                through = run.until - 1;
                publish(&mut session, &client, &settings, run.from, run.until).await;
                let published = summarizer_row(&mut session, now);
                assert_eq!(published["state"], "idle");
                assert_eq!(published["wrapup"]["done_messages"], through);
                assert_eq!(published["wrapup"]["runs_done"], runs_done);
                assert_eq!(published["wrapup"]["total_messages"], 24);
                assert_eq!(published["unsummarized_messages"], 25 - through);
            }
            assert!(runs_done > 1);
            let finished = summarizer_row(&mut session, now);
            assert_eq!(finished["wrapup"]["ended"], "finished");
            assert_eq!(finished["wrapup"]["through_message_id"], "m24");
            assert!(finished["wrapup"].get("reason").is_none());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summarizer_status_keeps_wrapup_during_wait_failure_and_session_stop() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    let now = 100_000;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(now, async {
            schedule(&mut session, &client, &settings, 0).await;
            assert!(session.pending_wrapup_summary(&settings).is_some());
            let initial = summarizer_row(&mut session, now)["wrapup"].clone();
            session
                .summary_finished(
                    &client,
                    &settings,
                    Err(run::SummaryError::AccountWait(wait_until(now + 100))),
                    now,
                )
                .await;
            let waiting = summarizer_row(&mut session, now);
            assert_eq!(waiting["state"], "waiting");
            assert_eq!(waiting["on"], "account");
            assert_eq!(waiting["until_ms"], now + 100);
            assert_eq!(waiting["wrapup"], initial);
            assert!(session.pending_wrapup_summary(&settings).is_none());
            session.account_wait.as_mut().unwrap().refusal.until_ms = now;
            assert!(session.pending_wrapup_summary(&settings).is_some());
            assert_eq!(summarizer_row(&mut session, now)["state"], "running");
            session
                .summary_finished(
                    &client,
                    &settings,
                    Err(run::SummaryError::Failed("not for the apps".into())),
                    now,
                )
                .await;
            let paused = summarizer_row(&mut session, now);
            assert_eq!(paused["state"], "paused");
            assert_eq!(paused["wrapup"], initial);
            assert!(paused["until_ms"].as_i64().is_some());
            assert!(!paused.to_string().contains("not for the apps"));
            assert_eq!(paused["until_ms"], now + 60_000);
            let mut next = text(25, "new history");
            next.written_at = 120_000;
            session.index.extend([next]);
            assert!(session.pending_wrapup_summary(&settings).is_some());
            session
                .summary_finished(
                    &client,
                    &settings,
                    Err(run::SummaryError::SessionStopped(Box::new(
                        run::SummaryError::Failed("stopped".into()),
                    ))),
                    now,
                )
                .await;
            let stopped = summarizer_row(&mut session, now);
            assert_eq!(stopped["state"], "paused");
            assert!(stopped.get("until_ms").is_none());
            assert_eq!(stopped["wrapup"], initial);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summarizer_status_stops_only_for_a_missing_anchor() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    let now = 100_000;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(now, async {
            schedule(&mut session, &client, &settings, 2).await;
            assert_eq!(
                summarizer_row(&mut session, now)["wrapup"]["total_messages"],
                22
            );
            session.index.truncate(22);
            let stopped = summarizer_row(&mut session, now);
            assert_eq!(stopped["wrapup"]["ended"], "stopped");
            assert_eq!(stopped["wrapup"]["reason"], "history_changed");
            assert!(stopped["wrapup"].get("through_message_id").is_none());
            assert_eq!(stopped["wrapup"]["ended_ms"], now);
            assert_eq!(stopped["wrapup"]["done_messages"], 0);
            assert_eq!(stopped["unsummarized_messages"], 21);
            assert!(session.durable().wrapup_target.is_none());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summarizer_cold_read_keeps_a_sign_in_that_came_after_the_stop() {
    use crate::summary::account_wait::{AccountWait, SendKind, TEST_NOW_MS};
    use cortexkit_role_llm_runner::awaits::{AwaitParty, RunAwaits};
    use cortexkit_role_llm_runner::run::{states, RunResult};

    let now = 1_800_000_000_000_i64;
    for case in ["no_stop", "person_stop", "legacy_target"] {
        let (mut session, client, settings) = ready();
        session.index_ready = true;
        session.view_anchor = true;
        TEST_NOW_MS
            .scope(now, schedule(&mut session, &client, &settings, 0))
            .await;
        match case {
            "person_stop" => session.stop_wrapup_retry(),
            "legacy_target" => {
                let mut durable = session.durable();
                durable.wrapup_retry = None;
                let index = session.index.clone();
                let (mut restored, _, _) = ready();
                restored.restore(durable);
                restored.index = index;
                restored.index_ready = true;
                restored.view_anchor = true;
                restored.wrapup_timer_ready = true;
                session = restored;
            }
            _ => {}
        }

        let mut run = RunResult::new("child", states::PAUSED);
        run.awaits = Some(RunAwaits::new(AwaitParty::Person, now as u64));
        let wait = AccountWait::of_person(&run, SendKind::TurnOne, now).unwrap();
        TEST_NOW_MS
            .scope(now, async {
                session.begin_summary(&settings, 1, 5, false, false);
                session
                    .summary_finished(
                        &client,
                        &settings,
                        Err(run::SummaryError::AccountWait(wait)),
                        now,
                    )
                    .await;
                session.settle_wrapup_status();
                session.restore_wrapup_retry_schedule(now);
            })
            .await;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sessions.db");
        let store = crate::store::Store::open(&path).unwrap();
        store.save(&session.key, &session.durable()).unwrap();
        drop(store);
        let app = crate::app_read::AppRead::new(Some(path), None);
        let request = json!({"session": session.key, "section": "summarizer"});
        let read = || app.read("session_data.read", request.clone());
        app.summarizer_changed(&session.key, session.summarizer_projection());
        let live = read().await.unwrap()["row"]["summarizer"].clone();
        assert_eq!(live["on"], "person", "{case}");
        app.release(&session.key);
        let cold = read().await.unwrap()["row"]["summarizer"].clone();
        assert_eq!(cold["state"], "waiting", "{case}: {cold}");
        assert_eq!(cold["on"], "person", "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn summarizer_stop_mark_keeps_the_chats_sign_in_and_account_waits() {
    use crate::summary::account_wait::{AccountWait, SendKind, TEST_NOW_MS};
    use cortexkit_role_llm_runner::awaits::{AwaitParty, RunAwaits};
    use cortexkit_role_llm_runner::run::{states, RunResult};

    let now = 1_800_000_000_000_i64;
    TEST_NOW_MS
        .scope(now, async {
            for party in ["person", "account"] {
                for case in ["no_stop", "person_stop", "legacy_target"] {
                    let (mut session, client, settings) = ready();
                    session.index_ready = true;
                    session.view_anchor = true;
                    schedule(&mut session, &client, &settings, 0).await;
                    match case {
                        "person_stop" => session.stop_wrapup_retry(),
                        "legacy_target" => {
                            let mut durable = session.durable();
                            durable.wrapup_retry = None;
                            let index = session.index.clone();
                            let (mut restored, _, _) = ready();
                            restored.restore(durable);
                            restored.index = index;
                            restored.index_ready = true;
                            restored.view_anchor = true;
                            restored.wrapup_timer_ready = true;
                            session = restored;
                        }
                        _ => {}
                    }

                    // A pressure-triggered summary is not the wrap-up's timer.
                    session.begin_summary(&settings, 1, 5, false, false);
                    let until = now + 30 * 60_000;
                    let wait = if party == "person" {
                        let mut run = RunResult::new("child", states::PAUSED);
                        run.awaits = Some(RunAwaits::new(AwaitParty::Person, now as u64));
                        AccountWait::of_person(&run, SendKind::TurnOne, now).unwrap()
                    } else {
                        wait_until(until)
                    };
                    session
                        .summary_finished(
                            &client,
                            &settings,
                            Err(run::SummaryError::AccountWait(wait)),
                            now,
                        )
                        .await;
                    session.restore_wrapup_retry_schedule(now);
                    let row = summarizer_row(&mut session, now);
                    assert_eq!(row["state"], "waiting", "{party}/{case}");
                    assert_eq!(row["on"], party, "{party}/{case}");
                    assert!(row["wrapup"].get("ended").is_none());
                    let facts = preview_keep(&mut session, &client, &settings, Some(0))
                        .await
                        .facts
                        .unwrap();
                    assert_eq!(facts[3].data.state.as_deref(), Some("paused"));
                    if party == "account" {
                        assert_eq!(row["until_ms"], until);
                        assert_eq!(facts[4].data.value, Some((until - now) as f64));
                    } else {
                        assert!(row.get("until_ms").is_none());
                        assert_eq!(facts.len(), 4);
                    }
                    assert_eq!(session.wrapup_retry_deadline().is_none(), case != "no_stop");
                }
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summarizer_sign_in_wait_ends_when_an_emergency_run_starts() {
    use crate::summary::account_wait::{AccountWait, SendKind, TEST_NOW_MS};
    use cortexkit_role_llm_runner::awaits::{AwaitParty, RunAwaits};
    use cortexkit_role_llm_runner::run::{states, RunResult};

    let (mut session, client, settings) = ready();
    let now = 100_000_i64;
    let mut result = RunResult::new("child", states::PAUSED);
    result.awaits = Some(RunAwaits::new(AwaitParty::Person, now as u64));
    let wait = AccountWait::of_person(&result, SendKind::TurnOne, now).unwrap();
    TEST_NOW_MS
        .scope(now, async {
            session.account_refused(wait.clone());
            assert_eq!(summarizer_row(&mut session, now)["on"], "person");
            session.begin_summary(&settings, 1, 5, true, false);
            assert_eq!(summarizer_row(&mut session, now)["state"], "running");
            session
                .summary_finished(&client, &settings, Ok(None), now)
                .await;
            assert!(session.account_wait.as_ref().unwrap().holds(now));
            assert_eq!(summarizer_row(&mut session, now)["state"], "idle");

            session.account_refused(wait);
            assert_eq!(summarizer_row(&mut session, now)["on"], "person");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summarizer_status_distinguishes_sign_in_from_a_timed_account_wait() {
    use crate::summary::account_wait::{AccountWait, SendKind};
    use cortexkit_role_llm_runner::awaits::{AwaitParty, RunAwaits};
    use cortexkit_role_llm_runner::run::{states, RunResult};

    let (mut session, client, settings) = ready();
    let now = 100_000;
    session.begin_summary(&settings, 1, 5, false, false);
    let running = summarizer_row(&mut session, now);
    assert_eq!(running["state"], "running");
    assert!(running.get("wrapup").is_none());

    let mut result = RunResult::new("child", states::PAUSED);
    result.awaits = Some(RunAwaits::new(AwaitParty::Person, now as u64));
    let wait = AccountWait::of_person(&result, SendKind::TurnOne, now).unwrap();
    assert!(
        wait.person_ending.is_none(),
        "sign-in does not require an error ending"
    );
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::AccountWait(wait)),
            now,
        )
        .await;
    let waiting = summarizer_row(&mut session, now);
    assert_eq!(waiting["state"], "waiting");
    assert_eq!(waiting["on"], "person");
    assert!(waiting.get("until_ms").is_none());
    assert!(waiting.get("wrapup").is_none());
}

#[tokio::test(start_paused = true)]
async fn summarizer_replacement_uses_its_own_start_counts_and_run_attribution() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::store::Store::open(&temp.path().join("sessions.db")).unwrap());
    session.set_store(Some(store.clone()));
    let start = 10;
    let replace = 60;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(start, async {
            schedule(&mut session, &client, &settings, 0).await;
            assert!(session.pending_wrapup_summary(&settings).is_some());
        })
        .await;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(replace, async {
            let preview = preview_keep(&mut session, &client, &settings, Some(2)).await;
            let run = wire::ModuleRunRequest::new(
                request(&session, Some(2)),
                preview.version,
                "replacement",
            );
            assert_eq!(
                session
                    .command_run(&client, &settings, &run)
                    .await
                    .unwrap()
                    .outcome,
                "scheduled"
            );
            let accepted = summarizer_row(&mut session, replace);
            assert_eq!(
                accepted["wrapup"],
                json!({"started_ms":replace,"total_messages":22,"done_messages":0,"runs_done":0})
            );
            let saved = store.load(&session.key).unwrap();
            let checkpoint = saved.summarizer_status.unwrap().wrapup.unwrap();
            assert_eq!(checkpoint.started_ms, replace);
            assert_eq!(checkpoint.total_messages, 22);
            publish(&mut session, &client, &settings, 1, 5).await;
            let after_previous_run = summarizer_row(&mut session, replace);
            assert_eq!(after_previous_run["wrapup"]["done_messages"], 4);
            assert_eq!(after_previous_run["wrapup"]["runs_done"], 0);
            session.save().unwrap();
            let saved = store.load(&session.key).unwrap();
            assert_eq!(
                saved
                    .summarizer_status
                    .unwrap()
                    .wrapup
                    .unwrap()
                    .done_messages,
                4
            );
        })
        .await;
}

#[tokio::test]
async fn wrapup_preview_survives_append_notice_and_uses_current_boundary_and_facts() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    session.view_anchor = true;
    let p = preview_keep(&mut session, &client, &settings, Some(2)).await;
    assert_eq!(p.facts.as_ref().unwrap()[0].data.value, Some(22.0));
    let mut appended = vec![text(25, "new user prompt"), text(26, "new assistant reply")];
    appended[1].role = Role::Assistant;
    let mut n = notice(&session, 1, appended.last().map(cursor));
    n.entries = appended;
    n.conditions.last_prompt_tokens = Some(500);
    assert!(session.notice(&client, &settings, n).await.is_none());
    assert_eq!(session.index.cursor().unwrap().ordinal, 26);
    let current = preview_keep(&mut session, &client, &settings, Some(2)).await;
    assert_eq!(current.version, p.version);
    let r = wire::ModuleRunRequest::new(request(&session, Some(2)), p.version, "continued-session");
    let answer = session.command_run(&client, &settings, &r).await.unwrap();
    assert_eq!(answer.outcome, "scheduled");
    let facts = answer.facts.unwrap();
    assert_eq!(facts[0].data.value, Some(24.0));
    assert_eq!(facts[1].data.value, Some(2400.0));
    assert_eq!(facts[2].data.value, Some(2.0));
    assert_eq!(session.pending_wrapup_summary(&settings).unwrap().until, 25);
}

#[tokio::test(start_paused = true)]
async fn wrapup_notices_keep_both_message_clock_holds() {
    for failed in [false, true] {
        let (mut session, client, settings) = ready();
        session.index_ready = true;
        session.view_anchor = true;
        schedule(&mut session, &client, &settings, 0).await;
        assert!(session.pending_wrapup_summary(&settings).is_some());
        let result = if failed {
            Err(run::SummaryError::Failed("fixture failure".into()))
        } else {
            Ok(None)
        };
        session
            .summary_finished(&client, &settings, result, 100000)
            .await;
        tokio::time::advance(std::time::Duration::from_secs(120)).await;
        assert!(
            session.decide_notice(&settings).summary.is_none(),
            "notice kept the hold: failed={failed}"
        );
        let mut newer = text(25, "new user prompt");
        newer.written_at = 120_000;
        session.index.extend([newer]);
        let run = session
            .decide_notice(&settings)
            .summary
            .expect("new message releases the hold");
        assert_eq!(run.trigger, Some("wrapup"));
    }
}

#[tokio::test(start_paused = true)]
async fn summarizer_publication_uses_current_target_attribution_without_a_local_launch() {
    for belongs_to_current_target in [false, true] {
        let (mut session, client, settings) = ready();
        let now = 100_000;
        session.index_ready = true;
        schedule(&mut session, &client, &settings, 0).await;
        assert!(!session.summarizing);
        session.drain.record_failure(session.clock());
        // A reattached child comes with an association, not a local start.
        session.wrapup_attempt = belongs_to_current_target;
        publish(&mut session, &client, &settings, 1, 5).await;
        let first = summarizer_row(&mut session, now);
        let credited = u64::from(belongs_to_current_target);
        assert_eq!(first["wrapup"]["runs_done"], credited);
        assert_eq!(first["wrapup"]["done_messages"], 4);
        assert_eq!(
            session.drain.in_failure_backoff(session.clock()),
            !belongs_to_current_target
        );

        // Coverage from another child still counts. It must not inherit the
        // first child's association in the absence of a local begin_summary.
        publish(&mut session, &client, &settings, 5, 25).await;
        let second = summarizer_row(&mut session, now);
        assert_eq!(second["wrapup"]["runs_done"], credited);
        assert_eq!(second["wrapup"]["done_messages"], 24);
        assert_eq!(second["wrapup"]["ended"], "finished");
    }
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_paid_then_wait_stops_after_six_timer_runs() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    let start = 100_000;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(start, async {
            schedule(&mut session, &client, &settings, 0).await;
            assert!(session.pending_wrapup_summary(&settings).is_some());
            let failed_then_waited = |at| {
                Err(run::SummaryError::PaidThenWait {
                    error: "fixture failure after a paid run".into(),
                    wait: wait_until(at + 30_000),
                })
            };
            session
                .summary_finished(&client, &settings, failed_then_waited(start), start)
                .await;
            let waiting = summarizer_row(&mut session, start);
            assert_eq!(waiting["state"], "waiting");
            assert_eq!(waiting["on"], "account");
            assert_eq!(waiting["until_ms"], start + 30_000);
            for minutes in [1, 6, 21, 51, 111, 171] {
                let deadline = session
                    .wrapup_retry_deadline()
                    .expect("another charged try");
                assert_eq!(deadline.at_ms, start + minutes * 60_000);
                assert!(session
                    .fire_wrapup_retry(&settings, deadline, deadline.at_ms)
                    .is_some());
                session
                    .summary_finished(
                        &client,
                        &settings,
                        failed_then_waited(deadline.at_ms),
                        deadline.at_ms,
                    )
                    .await;
            }
            assert!(
                session.wrapup_retry_deadline().is_none(),
                "a seventh paid retry is not allowed"
            );
            assert!(session.wrapup_target.is_some());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_free_waits_back_off_and_end_at_twenty_four_hours() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    let start = 100_000;
    let budget = start + 24 * 60 * 60_000;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(start, async {
            schedule(&mut session, &client, &settings, 0).await;
            assert!(session.pending_wrapup_summary(&settings).is_some());
            let waiting = |until| Err(run::SummaryError::NeverRan(wait_until(until)));
            // A long wait is not shortened or polled at the first one-minute delay.
            session
                .summary_finished(&client, &settings, waiting(start + 180 * 60_000), start)
                .await;
            let mut at = start + 180 * 60_000;
            let mut delay = [5, 15, 30, 60, 60].into_iter();
            while at < budget {
                let next = session
                    .wrapup_retry_deadline()
                    .expect("free retries don't spend paid tries");
                assert_eq!(next.at_ms, at);
                assert!(session.fire_wrapup_retry(&settings, next, at).is_some());
                session
                    .summary_finished(&client, &settings, waiting(at + 20_000), at)
                    .await;
                at = (at + delay.next().unwrap_or(60) * 60_000).min(budget);
            }
            let cutoff = session.wrapup_retry_deadline().unwrap();
            assert_eq!(cutoff.at_ms, budget);
            assert!(session
                .fire_wrapup_retry(&settings, cutoff, budget)
                .is_none());
            session.restore_wrapup_retry_schedule(budget);
            assert!(session.wrapup_retry_deadline().is_none());
            assert!(session.wrapup_target.is_some());
            assert_eq!(summarizer_row(&mut session, budget)["state"], "paused");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_an_ordinary_publication_renews_the_retry_window() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    let started = 100_000;
    let cutoff = started + 24 * 60 * 60_000;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(started, async {
            session.begin_summary(&settings, 1, 5, false, false);
            schedule(&mut session, &client, &settings, 0).await;
            let publication = publication(&session, 1, 5);
            *client.entries.lock().unwrap() = session.index.entries().to_vec();
            session
                .summary_finished(&client, &settings, Ok(Some(publication)), cutoff - 10_000)
                .await;
            session.restore_wrapup_retry_schedule(cutoff - 10_000);
            let at = session.wrapup_retry_deadline().unwrap();
            assert_eq!(
                at.at_ms,
                cutoff + 50_000,
                "the latest publication, not acceptance, bounds the timer"
            );
            assert!(session.fire_wrapup_retry(&settings, at, at.at_ms).is_some());
            assert_eq!(
                summarizer_row(&mut session, at.at_ms)["wrapup"]["runs_done"],
                0
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_preview_and_read_agree_on_empty_and_stopped_pauses() {
    for stop in [false, true] {
        let (mut session, client, settings) = ready();
        session.index_ready = true;
        let now = 100_000;
        crate::summary::account_wait::TEST_NOW_MS
            .scope(now, async {
                schedule(&mut session, &client, &settings, 0).await;
                if stop {
                    session.stop_wrapup_retry();
                } else {
                    assert!(session.pending_wrapup_summary(&settings).is_some());
                    session
                        .summary_finished(&client, &settings, Ok(None), now)
                        .await;
                }
                let read = summarizer_row(&mut session, now);
                let facts = preview_keep(&mut session, &client, &settings, Some(0))
                    .await
                    .facts
                    .unwrap();
                assert_eq!(read["state"], "paused");
                assert_eq!(
                    facts[3].data.state.as_deref(),
                    Some("paused"),
                    "stopped={stop}"
                );
                assert_eq!(facts.len(), 4, "no account wait duration");
            })
            .await;
    }
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_due_job_is_consumed_even_with_a_run_in_flight() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    let now = 100_000;
    crate::summary::account_wait::TEST_NOW_MS
        .scope(now, async {
            schedule(&mut session, &client, &settings, 0).await;
            session.restore_wrapup_retry_schedule(now);
            let first = session.wrapup_retry_deadline().unwrap();
            // Normally begin_summary disarms the old time before the worker
            // receives the firing. Force the otherwise unreachable overlap.
            session.summarizing = true;
            assert!(session
                .fire_wrapup_retry(&settings, first, first.at_ms)
                .is_none());
            session.restore_wrapup_retry_schedule(first.at_ms);
            assert!(session.wrapup_retry_deadline().is_none());
            session.summarizing = false;
            session.restore_wrapup_retry_schedule(first.at_ms);
            assert_eq!(
                session.wrapup_retry_deadline().unwrap().at_ms,
                first.at_ms + 60_000
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_publication_resets_retry_count() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    session.conditions.context_window = 1000;
    session.conditions.output_reserve = 0;
    schedule(&mut session, &client, &settings, 0).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    let now = 100_000;
    session
        .summary_finished(&client, &settings, Ok(None), now)
        .await;
    let deadline = session.wrapup_retry_deadline().unwrap();
    let first = session
        .fire_wrapup_retry(&settings, deadline, deadline.at_ms)
        .unwrap();
    assert!(first.until < 25);
    publish(&mut session, &client, &settings, first.from, first.until).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    let now = deadline.at_ms;
    session
        .summary_finished(&client, &settings, Ok(None), now)
        .await;
    assert_eq!(session.wrapup_retry_deadline().unwrap().at_ms, now + 60_000);
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_older_failed_child_arms_the_first_retry() {
    for ordinary in [true, false] {
        let (mut session, client, settings) = ready();
        session.index_ready = true;
        if ordinary {
            session.begin_summary(&settings, 1, 5, false, false);
        } else {
            schedule(&mut session, &client, &settings, 0).await;
            assert!(session.pending_wrapup_summary(&settings).is_some());
        }
        let p = preview_keep(&mut session, &client, &settings, Some(2)).await;
        let request = wire::ModuleRunRequest::new(
            request(&session, Some(2)),
            p.version,
            "accept-while-running",
        );
        assert_eq!(
            session
                .command_run(&client, &settings, &request)
                .await
                .unwrap()
                .outcome,
            "scheduled"
        );
        let now = 100_000;
        assert!(session.wrapup_retry_deadline().is_none());
        assert!(!session.wrapup_attempt);
        session
            .summary_finished(&client, &settings, Ok(None), now)
            .await;
        let deadline = session.wrapup_retry_deadline().unwrap();
        assert_eq!(deadline.at_ms, now + 60_000);
        assert!(session
            .fire_wrapup_retry(&settings, deadline, deadline.at_ms)
            .is_some());
        assert_eq!(summarizer_row(&mut session, now)["wrapup"]["runs_done"], 0);
        session
            .summary_finished(&client, &settings, Ok(None), deadline.at_ms)
            .await;
        assert_eq!(
            session.wrapup_retry_deadline().unwrap().at_ms,
            deadline.at_ms + 5 * 60_000
        );
    }
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_older_publication_keeps_the_immediate_continuation() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    session.begin_summary(&settings, 1, 5, false, false);
    schedule(&mut session, &client, &settings, 0).await;
    publish(&mut session, &client, &settings, 1, 5).await;
    let row = summarizer_row(&mut session, 100_000);
    assert_eq!(row["wrapup"]["done_messages"], 4);
    assert_eq!(row["wrapup"]["runs_done"], 0);
    assert!(session.wrapup_retry_deadline().is_none());
    let next = session.pending_wrapup_summary(&settings).unwrap();
    assert_eq!(next.from, 5);
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_ordinary_publication_leaves_a_live_failure_mark_alone() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    session.begin_summary(&settings, 1, 5, false, false);
    schedule(&mut session, &client, &settings, 0).await;
    let clock = session.clock();
    session.drain.record_failure(clock);
    publish(&mut session, &client, &settings, 1, 5).await;
    assert_eq!(session.drain.failure_at, clock);
    assert!(session.drain.in_failure_backoff(clock));
    assert!(session.wrapup_retry_deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_yields_to_numbers_floor_and_charges_the_firing() {
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    schedule(&mut session, &client, &settings, 2).await;
    let entries = session
        .index
        .entries()
        .iter()
        .cloned()
        .map(|mut entry| {
            entry.numbers_unknown = entry.ordinal == 24;
            entry
        })
        .collect::<Vec<_>>();
    session.index = Default::default();
    session.index.extend(entries);
    session.restore_wrapup_retry_schedule(100_000);
    let mut at = 100_000;
    for delay in [1, 5, 15, 30, 60, 60] {
        at += 60_000 * delay;
        let deadline = session.wrapup_retry_deadline().unwrap();
        assert_eq!(deadline.at_ms, at);
        assert!(session.fire_wrapup_retry(&settings, deadline, at).is_none());
        assert!(!session.summarizing);
    }
    assert!(session.wrapup_retry_deadline().is_none());
    let due = session.decide_notice(&settings).summary.unwrap();
    assert_eq!(due.trigger, Some("numbers_unknown"));
}

/// A build before the spending limits reads only states without the member.
#[tokio::test(start_paused = true)]
async fn a_rearmed_wrapup_saves_a_spending_limit_and_only_that() {
    use crate::summary::account_wait::{now_ms, AccountWait, SendKind};
    let limit = json!({"limit": {"scope": "overall", "period": "day", "limit_nanos": 1,
        "spent_nanos": 1, "resets_at_ms": now_ms() + 600_000}});
    let limited = AccountWait::of_refusal(
        "spend_limit_reached",
        Some(&limit),
        SendKind::TurnOne,
        now_ms(),
    )
    .unwrap();
    let hold = serde_json::to_value(limited.spend_limit()).unwrap();
    for (wait, expected) in [
        (limited, Some(&hold)),
        (wait_until(now_ms() + 60_000), None),
    ] {
        let (mut session, client, settings) = ready();
        session.index_ready = true;
        schedule(&mut session, &client, &settings, 2).await;
        session.account_refused(wait);
        session.restore_wrapup_retry_schedule(now_ms());
        let saved = serde_json::to_value(session.durable().wrapup_retry.unwrap()).unwrap();
        assert!(!saved["wait"].is_null(), "{saved}");
        assert!(!saved["next"].is_null(), "{saved}");
        assert_eq!(saved.get("spend_limit"), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn a_persons_wrapup_asks_the_spending_tracker_now() {
    use crate::summary::account_wait::{now_ms, AccountWait, SendKind};
    let (mut session, client, settings) = ready();
    session.index_ready = true;
    let now = now_ms();
    let detail = json!({"limit": {"scope": "overall", "period": "day", "limit_nanos": 1,
        "spent_nanos": 1, "resets_at_ms": now + 3_600_000}});
    session.account_refused(
        AccountWait::of_refusal("spend_limit_reached", Some(&detail), SendKind::TurnOne, now)
            .unwrap(),
    );
    assert!(session.summary_due(&settings).is_none());
    schedule(&mut session, &client, &settings, 2).await;
    let job = session.summary_due(&settings).unwrap();
    assert!(job.ask_spend_limit_now);
    assert_eq!(job.trigger, Some("wrapup"));
}

#[tokio::test]
async fn wrapup_preview_wait_duration_is_remaining_time_and_floored_at_zero() {
    let (mut session, client, settings) = ready();
    let now = crate::summary::account_wait::now_ms();
    for until in [now + 60_000, now - 1] {
        session.account_refused(wait_until(until));
        let before = crate::summary::account_wait::now_ms();
        let p = preview_keep(&mut session, &client, &settings, Some(0)).await;
        let after = crate::summary::account_wait::now_ms();
        let wait = p
            .facts
            .as_ref()
            .unwrap()
            .iter()
            .find(|fact| fact.label == "Waits for")
            .expect("remaining account wait");
        assert_eq!(wait.data.unit.as_deref(), Some("duration"));
        let remaining = wait.data.value.unwrap();
        assert!(remaining >= (until - after).max(0) as f64);
        assert!(remaining <= (until - before).max(0) as f64);
        assert!(!p
            .facts
            .unwrap()
            .iter()
            .any(|fact| fact.label.contains("epoch")));
    }
}

#[tokio::test]
async fn wrapup_preview_version_ignores_account_wait_metadata_but_tracks_admission() {
    let (mut session, client, settings) = ready();
    let now = crate::summary::account_wait::now_ms();
    session.account_refused(wait_until(now + 60_000));
    let p = preview_keep(&mut session, &client, &settings, Some(0)).await;
    session.account_refused(wait_until(now + 120_000));
    session.account_wait.as_mut().unwrap().refusal.code = "account_selection_final".into();
    let waiting = preview_keep(&mut session, &client, &settings, Some(0)).await;
    assert_eq!(p.version, waiting.version);
    session.account_wait.as_mut().unwrap().refusal.until_ms = now - 1;
    let resumed = preview_keep(&mut session, &client, &settings, Some(0)).await;
    assert_ne!(p.version, resumed.version);
}

#[tokio::test]
async fn wrapup_no_progress_stops_drain_and_invalid_arguments_are_rejected() {
    let (mut session, client, settings) = ready();
    schedule(&mut session, &client, &settings, 0).await;
    assert!(session.pending_wrapup_summary(&settings).is_some());
    session
        .summary_finished(&client, &settings, Ok(None), 100)
        .await;
    assert!(session.pending_wrapup_summary(&settings).is_none());
    assert!(session.durable().wrapup_target.is_some());
    for value in [
        json!(-1),
        json!(1.5),
        json!(9_007_199_254_740_992_u64),
        json!("2"),
        json!(null),
    ] {
        let mut r = request(&session, None);
        r.args.insert("messages_to_keep".into(), value);
        let body = serde_json::to_vec(&json!({"method":"commands.preview", "params":r})).unwrap();
        assert_eq!(
            commands::decode(&body).err().unwrap().code,
            "invalid_params"
        );
    }
}

/// A run remembers what the summaries covered when it started, not when it
/// ended: a summary that was there and went leaves a gap before its own.
#[tokio::test]
async fn a_wrapup_run_is_dropped_when_the_summary_before_it_went() {
    let (mut session, client, settings) = ready();
    schedule(&mut session, &client, &settings, 0).await;
    publish(&mut session, &client, &settings, 1, 5).await;
    assert_eq!(session.summaries.len(), 1);
    let run = session.pending_wrapup_summary(&settings).unwrap();
    assert_eq!(run.from, 5);
    session.summaries.truncate(0);
    publish(&mut session, &client, &settings, run.from, run.until).await;
    assert!(session.summaries.is_empty());
    assert!(!session.has_pending_publication());
    assert_eq!(session.app.failures, 1);
}
