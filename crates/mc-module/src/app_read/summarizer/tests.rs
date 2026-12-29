use super::*;
use crate::summary::account_wait::TEST_NOW_MS;
use futures_util::FutureExt;

const NOW: i64 = 1_800_000_000_000;

async fn cache_stats(app: &AppRead) -> (usize, usize) {
    let (tx, rx) = oneshot::channel();
    app.tx.send(Command::CacheStats(tx)).unwrap();
    rx.await.unwrap()
}

fn status(replica: &mut Replica, key: &SessionRef) -> Value {
    replica
        .read(
            "session_data.read",
            &json!({"session":key,"section":"summarizer"}),
        )
        .unwrap()["row"]["summarizer"]
        .clone()
}

fn ended(kind: Ending) -> Wrapup {
    let mut wrapup = Wrapup {
        done_messages: if matches!(kind, Ending::Finished { .. }) {
            70
        } else {
            40
        },
        runs_done: 2,
        ..Wrapup::new(NOW - 80_000, 1, 70)
    };
    wrapup.end(kind, NOW - 10_000);
    wrapup
}

fn finished() -> Wrapup {
    ended(Ending::Finished {
        through_message_id: "m70".into(),
    })
}

fn fixture_projection() -> Projection {
    Projection {
        saved: Saved {
            unsummarized_messages: Some(30),
            unsummarized_tokens: Some(3200),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn unchanged_delta() -> Update {
    let snapshot = super::super::tests::fixture();
    Update {
        key: snapshot.key,
        header: Arc::new(Header {
            base: snapshot.base,
            newest: snapshot.newest,
            ready: snapshot.ready,
            meta: snapshot.meta,
            breakdown: snapshot.breakdown,
            window: snapshot.window,
        }),
        head: Default::default(),
        rows: Vec::new(),
        reset_from: None,
        prune_before: None,
        summaries_changed: false,
        decisions: None,
        reverted: false,
        whole: false,
    }
}

#[tokio::test(start_paused = true)]
async fn samples_v33() {
    use super::super::tests::{check_tagged_samples, key, replica, tagged_json_samples};

    TEST_NOW_MS.scope(NOW, async {
        let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v32"));
        let key = key();
        let mut replica = replica(None);
        let base = fixture_projection();
        let wrapup = Wrapup { done_messages: 40, runs_done: 2, ..Wrapup::new(NOW - 40_000, 1, 70) };
        let mut retry = Retry::default();
        retry.arm_fixture(NOW - 30_000);
        let mut legacy = Retry::default();
        legacy.stop();
        let mut late = Retry::default();
        late.arm_fixture(NOW - 60_001);
        let mut expired_window = Retry::default();
        expired_window.arm_fixture(NOW - 24 * 60 * 60_000);
        let stopped = Projection {
            timer_live: true,
            retry: Some(legacy.clone()),
            saved: Saved { wrapup: Some(wrapup.clone()), ..base.saved.clone() },
            ..base.clone()
        };
        let fixtures = [
            ("paused", Projection { timer_live: true, retry: Some(retry), saved: Saved { wrapup: Some(wrapup.clone()), paused: true, ..base.saved.clone() }, ..base.clone() }),
            ("paused-no-timer", Projection { saved: Saved { paused: true, ..base.saved.clone() }, ..base.clone() }),
            ("waiting-person-after-retry-floor", Projection { wait: Some((Party::Person, NOW - 1)), ..base.clone() }),
            ("waiting-person-stopped-wrapup", Projection { wait: Some((Party::Person, NOW - 1)), ..stopped.clone() }),
            ("waiting-account-stopped-wrapup", Projection { wait: Some((Party::Account, NOW + 60_000)), ..stopped }),
            ("wrapup-stopped-summarizer-off", Projection { saved: Saved { wrapup: Some(ended(Ending::SummarizerOff)), ..base.saved.clone() }, ..base.clone() }),
            ("wrapup-recovered", Projection { timer_live: true, retry: Some(legacy), saved: Saved { wrapup: Some(Wrapup::new(NOW, 40, 30)), ..base.saved.clone() }, ..base.clone() }),
            ("wrapup-paused-after-retry-window", Projection { timer_live: true, retry: Some(expired_window), saved: Saved { wrapup: Some(wrapup.clone()), ..base.saved.clone() }, ..base.clone() }),
            ("wrapup-paused-after-retry-time", Projection { timer_live: true, retry: Some(late), saved: Saved { wrapup: Some(wrapup), ..base.saved.clone() }, ..base.clone() }),
        ];
        assert!(samples.remove("summarizer-paused.json").is_some());
        assert!(samples.remove("summarizer-paused-until-passed.json").is_some());
        let params = json!({"session":key,"section":"summarizer"});
        for (name, projection) in fixtures {
            replica.update_summarizer(&key, projection);
            let mut answer = replica.read("session_data.read", &params).unwrap();
            answer["as_of_ms"] = json!(NOW);
            let name = format!("summarizer-{name}");
            let sample = json!({"name":name,"request":{"method":"session_data.read","params":params},"response":{"result":answer}});
            let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
            assert!(samples.insert(format!("{name}.json"), bytes).is_none());
        }

        check_tagged_samples(&testdata, "v33", samples);
    }).await;
}

fn saved_checkpoint() -> crate::store::Durable {
    crate::store::Durable {
        version: 42,
        wrapup_target: Some(crate::session::wrapup::Target {
            until: 901,
            last_mid: "target".into(),
            switch: false,
            host: false,
        }),
        wrapup_retry: Some({
            let mut retry = Retry::default();
            retry.arm_fixture(186_810);
            retry
        }),
        summarizer_status: Some(Saved {
            unsummarized_messages: Some(1000),
            unsummarized_tokens: Some(12_000),
            paused: true,
            wrapup: Some(Wrapup {
                done_messages: 110,
                runs_done: 2,
                ..Wrapup::new(123_456, 1, 900)
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn summarizer_checkpoint_round_trips() {
    let temp = tempfile::tempdir().unwrap();
    let external = std::env::var_os("MC_TEST_SUMMARIZER_CHECKPOINT");
    let path = external
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| temp.path().join("sessions.db"));
    let store = crate::store::Store::open(&path).unwrap();
    let key = SessionRef::new("rollback", "fixture", "status");
    let expected = saved_checkpoint();
    store.save(&key, &expected).unwrap();
    assert_eq!(store.load(&key), Some(expected));

    let recovered = crate::store::Durable {
        summarizer_status: Some(Saved {
            wrapup: Some(Wrapup::new(700_000, 850, 51)),
            ..Default::default()
        }),
        ..saved_checkpoint()
    };
    let stopped = crate::store::Durable {
        wrapup_target: None,
        wrapup_retry: None,
        summarizer_status: Some(Saved {
            wrapup: Some(ended(Ending::SummarizerOff)),
            ..Default::default()
        }),
        ..saved_checkpoint()
    };
    for (name, state) in [("recovered", recovered), ("off", stopped)] {
        let key = SessionRef::new("rollback", "fixture", name);
        store.save(&key, &state).unwrap();
        assert_eq!(store.load(&key), Some(state));
    }
}

#[tokio::test]
async fn summarizer_cold_cache_reuses_the_checkpoint_and_invalidates_on_save() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let mut store = crate::store::Store::open(&path).unwrap();
    let key = SessionRef::new("rollback", "fixture", "status");
    let mut checkpoint = saved_checkpoint();
    store.save(&key, &checkpoint).unwrap();
    let app = AppRead::new(Some(path.clone()), None);
    store.notify_saves(app.clone());
    let params = json!({"session":key,"section":"summarizer"});
    let first = app.read("session_data.read", params.clone()).await.unwrap();
    assert_eq!(first["row"]["summarizer"]["unsummarized_messages"], 1000);

    // A second extraction would fail. Bypass the only writer deliberately
    // for this probe, so the read can only use its cached checkpoint.
    let conn = Connection::open(path).unwrap();
    conn.execute("UPDATE sessions SET state='not JSON'", [])
        .unwrap();
    let repeated = app.read("session_data.read", params.clone()).await.unwrap();
    assert_eq!(repeated["row"], first["row"]);

    checkpoint
        .summarizer_status
        .as_mut()
        .unwrap()
        .unsummarized_messages = Some(999);
    store.save(&key, &checkpoint).unwrap();
    let updated = app.read("session_data.read", params).await.unwrap();
    assert_eq!(updated["row"]["summarizer"]["unsummarized_messages"], 999);
    assert_eq!(cache_stats(&app).await, (0, 0));
}

#[test]
fn summarizer_cold_cache_is_bounded_by_least_recent_read_and_drops_on_setup() {
    let mut replica = super::super::tests::replica(None);
    let key = |n: usize| SessionRef::new("runner", "fixture", n.to_string());
    for n in 0..COLD_LIMIT {
        replica.read_summarizer(&key(n), &Map::new(), NOW).unwrap();
    }
    replica.read_summarizer(&key(0), &Map::new(), NOW).unwrap();
    replica
        .read_summarizer(&key(COLD_LIMIT), &Map::new(), NOW)
        .unwrap();
    let cold = &replica.summarizers.cold;
    assert_eq!(cold.entries.len(), 512);
    assert_eq!(cold.order.len(), 512);
    assert!(
        cold.entries.contains_key(&key(0)),
        "a repeated read preserves the entry"
    );
    assert!(
        !cold.entries.contains_key(&key(1)),
        "the next least recently read leaves"
    );
    replica.seed_summarizer(&key(0), true);
    assert!(!replica.summarizers.cold.entries.contains_key(&key(0)));
    assert!(replica.summarizers.entries[&key(0)].active);
}

#[test]
fn summarizer_distinguishes_account_limits_from_other_capacity_holds() {
    use crate::summary::account_wait::{AccountWait, SendKind, ROUTING_NOT_READY};
    use cortexkit_role_llm_runner::run::{states, RunError, RunReason, RunResult};

    let send = SendKind::TurnOne;
    let refusal = |code: &str, detail: Value| crate::routing::RouteError {
        code: code.into(),
        message: "not part of the read".into(),
        detail: Some(detail),
    };
    let routing = |reason| {
        AccountWait::of_routing(&refusal("no_route", json!({"reason":reason})), send, NOW).unwrap()
    };
    let mut paused = RunResult::new("child", states::PAUSED);
    paused.reason = Some(RunReason::ConcurrencyFull.into());
    let cases = [
        (routing("quota_or_cooldown"), "account"),
        (routing("accounts_blocked"), "capacity"),
        (routing("concurrency_full"), "capacity"),
        (
            AccountWait::of_routing_unready(&refusal(ROUTING_NOT_READY, json!({})), send, NOW)
                .unwrap(),
            "capacity",
        ),
        (
            AccountWait::retry_at((NOW + 5_000) as u64, send, NOW),
            "capacity",
        ),
        (
            AccountWait::of_refusal("account_limit_exhausted", None, send, NOW).unwrap(),
            "account",
        ),
        (
            AccountWait::of_refusal("concurrency_full", None, send, NOW).unwrap(),
            "capacity",
        ),
        (
            AccountWait::of_run_error(
                &RunError::new("provider", "not part of the read", "concurrency_full"),
                send,
                NOW,
            )
            .unwrap(),
            "capacity",
        ),
        (
            AccountWait::of_paused_run(&paused, Some((NOW + 60_000) as u64), send, NOW).unwrap(),
            "capacity",
        ),
    ];
    for (wait, party) in cases {
        let projection = Projection {
            wait: Some((wait.party(), wait.until_ms)),
            ..Default::default()
        };
        assert_eq!(
            projection.row(NOW)["summarizer"],
            json!({"state":"waiting","on":party,"until_ms":wait.until_ms}),
            "{}",
            wait.code
        );
    }
}

#[tokio::test(start_paused = true)]
async fn summarizer_cold_legacy_target_has_no_invented_counts_or_progress() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let key = SessionRef::new("rollback", "fixture", "status");
    let mut legacy = saved_checkpoint();
    legacy.summarizer_status = None;
    legacy.wrapup_retry = None;
    store.save(&key, &legacy).unwrap();
    let app = AppRead::new(Some(path), None);
    let params = json!({"session":key,"section":"summarizer"});
    let result = app.read("session_data.read", params.clone()).await.unwrap();
    assert_eq!(result["row"], json!({"summarizer":{"state":"idle"}}));
    let mut params = params;
    params["if_version"] = result["version"].clone();
    let result = app.read("session_data.read", params).await.unwrap();
    assert_eq!(result["state"], "unchanged");
    assert!(result.get("row").is_none());
    assert_eq!(
        cache_stats(&app).await,
        (0, 0),
        "never hydrate transcript rows"
    );
}

#[tokio::test(start_paused = true)]
async fn summarizer_released_and_restarted_reads_keep_exact_progress() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let key = SessionRef::new("rollback", "fixture", "status");
    let checkpoint = saved_checkpoint();
    store.save(&key, &checkpoint).unwrap();
    let params = json!({"session":key,"section":"summarizer"});
    let app = AppRead::new(Some(path.clone()), None);
    app.summarizer_changed(
        &key,
        Projection {
            saved: checkpoint.summarizer_status.unwrap(),
            retry: checkpoint.wrapup_retry,
            ..Default::default()
        },
    );
    let loaded = app.read("session_data.read", params.clone()).await.unwrap();
    assert_eq!(loaded["row"]["summarizer"]["wrapup"]["runs_done"], 2);
    assert_eq!(loaded["row"]["summarizer"]["wrapup"]["done_messages"], 110);
    app.release(&key);
    let freed = app.read("session_data.read", params.clone()).await.unwrap();
    assert_eq!(freed["row"], loaded["row"]);
    assert_eq!(cache_stats(&app).await, (0, 0));
    drop(app);
    let restarted = AppRead::new(Some(path), None);
    let cold = restarted.read("session_data.read", params).await.unwrap();
    assert_eq!(cold["row"], loaded["row"]);
    assert_eq!(cache_stats(&restarted).await, (0, 0));
}

#[tokio::test]
async fn summarizer_reads_idle_after_a_quota_limited_chat_is_freed() {
    use crate::summary::drain::{Drain, Usage};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let key = super::super::tests::key();
    let mut drain = Drain::default();
    let mut usage = Usage {
        now: NOW,
        percentage: 70.0,
        threshold: 65.0,
        force: false,
        usable: 654_000,
        per_run_cap: 65_400,
    };
    assert!(drain.reserve(&usage, 65_400).is_some());
    usage.now += 34_000;
    assert!(drain.reserve(&usage, 65_400).is_some());
    usage.now = NOW + 169_000;
    assert_eq!(drain.spent, 130_800);
    assert!(drain.exhausted(&usage));
    assert!(!drain.in_failure_backoff(usage.now));

    let saved = Saved {
        unsummarized_messages: Some(148),
        unsummarized_tokens: Some(150_997),
        ..Default::default()
    };
    // The last pass ignored a stale prompt reading but saved its summarizer
    // counts. Neither quota exhaustion nor a stale reading starts a backoff.
    store
        .save(
            &key,
            &crate::store::Durable {
                drain,
                reading_stale: true,
                summarizer_status: Some(saved.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let mut replica = super::super::tests::replica(None);
    replica.store = Some(Connection::open(path).unwrap());
    let idle = json!({
        "state":"idle", "unsummarized_messages":148, "unsummarized_tokens":150_997
    });
    TEST_NOW_MS
        .scope(NOW + 203_000, async {
            replica.update_summarizer(
                &key,
                Projection {
                    saved,
                    ..Default::default()
                },
            );
            assert_eq!(status(&mut replica, &key), idle);
        })
        .await;
    TEST_NOW_MS
        .scope(NOW + 3_104_000, async {
            replica.release(&key);
            assert!(!replica.summarizers.entries.contains_key(&key));
            assert!(!replica.summarizers.cold.entries.contains_key(&key));
        })
        .await;
    TEST_NOW_MS
        .scope(NOW + 3_537_000, async {
            assert_eq!(status(&mut replica, &key), idle);
            assert!(replica.summarizers.cold.entries.contains_key(&key));
            assert_eq!(status(&mut replica, &key), idle);
        })
        .await;
}

#[test]
fn paused_summarizer_reads_log_the_projection_source_and_cause() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let mut replica = super::super::tests::replica(None);
    let key = |mid| SessionRef::new("runner", "fixture", mid);
    let saved = key("saved");
    let legacy = key("legacy");
    let failure = key("failure");
    let retrying = key("retrying");
    let saved_pause = Saved {
        paused: true,
        ..Default::default()
    };
    store
        .save(
            &saved,
            &crate::store::Durable {
                summarizer_status: Some(saved_pause.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    replica.store = Some(Connection::open(path).unwrap());
    replica.summarizers.cold.insert(
        legacy.clone(),
        Projection {
            saved: Saved {
                legacy_pause: Some(NOW - 1),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    replica.update_summarizer(
        &failure,
        Projection {
            saved: saved_pause,
            failure_at_ms: Some(NOW - 20_000),
            ..Default::default()
        },
    );
    let mut retry = Retry::default();
    retry.arm_fixture(NOW);
    replica.update_summarizer(
        &retrying,
        Projection {
            retry: Some(retry),
            ..Default::default()
        },
    );

    let (_, log) = crate::test_log::logged(|| {
        for key in [&saved, &saved, &legacy, &failure, &retrying] {
            let reply = replica.read_summarizer(key, &Map::new(), NOW).unwrap();
            assert_eq!(reply["row"]["summarizer"], json!({"state":"paused"}));
        }
    });
    let lines: Vec<_> = log
        .lines()
        .filter(|line| line.contains("ck-mc: app read: summarizer answered paused"))
        .collect();
    assert_eq!(lines.len(), 4, "{log}");
    for (line, fields) in lines.into_iter().zip([
        &[
            "runner=runner harness=fixture session=saved projection_source=store",
            "cause=saved_pause saved_pause=true",
        ][..],
        &[
            "session=legacy projection_source=cold_cache cause=legacy_pause",
            "legacy_pause_ms=1799999999999",
        ],
        &[
            "session=failure projection_source=tracked cause=failure_backoff",
            "failure_at_ms=1799999980000",
        ],
        &[
            "session=retrying projection_source=tracked cause=wrapup_retry",
            "retry_tries=0",
            "retry_next_ms=Some(1800000060000)",
            "retry_stopped=false",
            "retry_expires_ms=Some(1800086400000)",
            "retry_timer_live=false",
        ],
    ]) {
        for field in fields {
            assert!(line.contains(field), "missing {field:?} from {line:?}");
        }
    }
}

#[test]
fn paused_summarizer_log_limit_resets_per_session_after_one_minute() {
    let now = Instant::now();
    let first = SessionRef::new("runner", "fixture", "first");
    let second = SessionRef::new("runner", "fixture", "second");
    let mut limit = PauseLogs::default();
    assert!(limit.permit(&first, now));
    assert!(limit.permit(&second, now + Duration::from_secs(30)));
    assert!(!limit.permit(&first, now + Duration::from_secs(59)));
    assert!(limit.permit(&first, now + Duration::from_secs(60)));
    assert!(!limit.permit(&second, now + Duration::from_secs(60)));
    assert!(limit.permit(&first, now + Duration::from_secs(120)));
    assert!(!limit.last.contains_key(&second));
}

#[tokio::test(start_paused = true)]
async fn summarizer_pre_user_before_setup_does_not_retire_a_finished_wrapup() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let key = SessionRef::new("rollback", "fixture", "status");
    let mut checkpoint = saved_checkpoint();
    checkpoint.wrapup_target = None;
    checkpoint.wrapup_retry = None;
    checkpoint.summarizer_status.as_mut().unwrap().wrapup = Some(finished());
    store.save(&key, &checkpoint).unwrap();
    let module = crate::module::Module::new(
        crate::transport::SubcRunnerClient::new(
            temp.path().join("no-daemon.json"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
        crate::pass::Settings::default(),
        None,
        Some(store),
    );
    module
        .pre_user(&key, "next request", (NOW + 2 * RETENTION_MS) as u64)
        .await;
    let answer = module
        .app_request(
            "session_data.read",
            json!({"session":key,"section":"summarizer"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["row"]["summarizer"]["wrapup"]["ended"], "finished");
    assert_eq!(
        answer["row"]["summarizer"]["wrapup"]["through_message_id"],
        "m70"
    );
    let stored = crate::store::Store::open(&path)
        .unwrap()
        .load(&key)
        .unwrap();
    assert_eq!(stored.summarizer_status, checkpoint.summarizer_status);
}

#[tokio::test(start_paused = true)]
async fn summarizer_watch_only_hints_for_its_watched_fields() {
    use super::super::tests::{key, replica};
    TEST_NOW_MS
        .scope(NOW, async {
            let mut replica = replica(None);
            let key = key();
            let mut watch = replica
                .subscribe("desktop".into(), &json!({"sessions":[key]}))
                .unwrap();
            assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
            let mut projection = fixture_projection();
            let updates = [
                "idle",
                "new raw message",
                "running",
                "waiting account",
                "account deadline",
                "waiting person",
                "paused",
                "wrapup",
                "publish and restart",
                "finished",
            ];
            for update in updates {
                match update {
                    "new raw message" => projection.saved.unsummarized_messages = Some(31),
                    "running" => projection.running = true,
                    "waiting account" => {
                        projection.running = false;
                        projection.wait = Some((Party::Account, NOW + 100));
                    }
                    "waiting person" => projection.wait = Some((Party::Person, NOW + 100)),
                    "account deadline" => projection.wait = Some((Party::Account, NOW + 200)),
                    "paused" => {
                        projection.wait = None;
                        projection.saved.paused = true;
                    }
                    "wrapup" => {
                        projection.running = true;
                        projection.saved.paused = false;
                        projection.saved.wrapup = Some(Wrapup::new(NOW, 1, 25));
                    }
                    "publish and restart" => {
                        projection.saved.unsummarized_messages = Some(25);
                        let wrapup = projection.saved.wrapup.as_mut().unwrap();
                        wrapup.done_messages = 5;
                        wrapup.runs_done = 1;
                    }
                    "finished" => {
                        projection.running = false;
                        projection.saved.wrapup = Some(finished());
                    }
                    _ => {}
                }
                replica.update_projection(unchanged_delta(), Some(projection.clone()));
                let notice = watch
                    .recv()
                    .now_or_never()
                    .unwrap_or_else(|| panic!("missing hint for {update}"))
                    .unwrap()
                    .unwrap();
                assert_eq!(notice["sessions"], json!([key]));
                assert!(watch.recv().now_or_never().is_none());
                replica.update_projection(unchanged_delta(), Some(projection.clone()));
                assert!(watch.recv().now_or_never().is_none());
            }
            projection.saved.unsummarized_tokens = Some(41);
            replica.update_projection(unchanged_delta(), Some(projection));
            assert!(watch.recv().now_or_never().is_none());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_read_drops_a_passed_retry_time_even_before_the_worker_fires() {
    use super::super::tests::{key, replica};

    let key = key();
    let mut replica = replica(None);
    let mut watch = replica
        .subscribe("desktop".into(), &json!({"sessions":[key]}))
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    let mut retry = Retry::default();
    retry.arm_fixture(NOW);
    let at = retry.next().unwrap().at_ms;
    let mut projection = fixture_projection();
    projection.saved.wrapup = Some(Wrapup::new(NOW, 1, 25));
    projection.timer_live = true;
    projection.retry = Some(retry);
    TEST_NOW_MS
        .scope(NOW, async {
            replica.update_projection(unchanged_delta(), Some(projection));
            assert!(watch.recv().now_or_never().is_some());
            assert_eq!(status(&mut replica, &key)["until_ms"], at);
        })
        .await;
    TEST_NOW_MS
        .scope(at, async {
            let overdue = status(&mut replica, &key);
            assert_eq!(overdue["state"], "paused");
            assert!(overdue.get("until_ms").is_none());
            replica.summarizers.expire(at, &mut replica.watches);
            assert_eq!(
                watch.recv().now_or_never().unwrap().unwrap().unwrap()["sessions"],
                json!([key])
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_status_and_hints_show_armed_fired_and_spent_retry() {
    use super::super::tests::{key, replica};

    TEST_NOW_MS
        .scope(NOW, async {
            let key = key();
            let mut replica = replica(None);
            let mut watch = replica
                .subscribe("desktop".into(), &json!({"sessions":[key]}))
                .unwrap();
            assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
            let mut retry = Retry::default();
            retry.arm_fixture(NOW);
            let next = retry.next().unwrap().at_ms;
            let mut paused = fixture_projection();
            paused.saved.paused = true;
            paused.saved.wrapup = Some(Wrapup::new(NOW - 1000, 1, 25));
            replica.update_projection(unchanged_delta(), Some(paused.clone()));
            assert!(watch.recv().now_or_never().is_some());
            assert!(status(&mut replica, &key).get("until_ms").is_none());

            let mut armed = paused.clone();
            armed.retry = Some(retry);
            armed.timer_live = true;
            let mut running = paused.clone();
            running.running = true;
            let mut spent = paused;
            spent.retry = Some(
                serde_json::from_value(json!({"tries":6,"next":null,"stopped":false})).unwrap(),
            );
            for (projection, state, until) in [
                (armed, "paused", Some(next)),
                (running, "running", None),
                (spent, "paused", None),
            ] {
                replica.update_projection(unchanged_delta(), Some(projection.clone()));
                let hint = watch
                    .recv()
                    .now_or_never()
                    .expect("timer change hint")
                    .unwrap()
                    .unwrap();
                assert_eq!(hint["sessions"], json!([key]));
                let row = status(&mut replica, &key);
                assert_eq!(row["state"], state);
                assert_eq!(row.get("until_ms").and_then(Value::as_i64), until);
                replica.update_projection(unchanged_delta(), Some(projection));
                assert!(watch.recv().now_or_never().is_none());
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summarizer_retention_waits_for_both_conditions_and_hints_when_due() {
    use super::super::tests::{key, replica};
    TEST_NOW_MS
        .scope(NOW, async {
            let key = key();
            for next_turn in [NOW + 40_000, NOW + 900_000] {
                let mut replica = replica(None);
                let mut watch = replica
                    .subscribe("desktop".into(), &json!({"sessions":[key]}))
                    .unwrap();
                assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
                let mut wrapup = finished();
                let mut projection = fixture_projection();
                projection.saved.wrapup = Some(wrapup.clone());
                assert!(replica.update_summarizer(&key, projection.clone()));
                assert!(projection.wrapup(NOW + 100 * RETENTION_MS).is_some());
                assert!(wrapup.pre_user(next_turn));
                assert!(!wrapup.pre_user(next_turn + 100));
                projection.saved.wrapup = Some(wrapup);
                assert!(
                    !replica.update_summarizer(&key, projection.clone()),
                    "recording an unexpired deadline doesn't alter the read"
                );
                let deadline = next_turn.max(NOW - 10_000 + RETENTION_MS);
                assert!(projection.wrapup(deadline - 1).is_some());
                assert!(projection.wrapup(deadline).is_none());
                replica
                    .summarizers
                    .expire(deadline - 1, &mut replica.watches);
                assert!(watch.recv().now_or_never().is_none());
                replica.summarizers.expire(deadline, &mut replica.watches);
                assert_eq!(
                    watch.recv().now_or_never().unwrap().unwrap().unwrap()["sessions"],
                    json!([key])
                );
                replica
                    .summarizers
                    .expire(deadline + 1, &mut replica.watches);
                assert!(watch.recv().now_or_never().is_none());
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summarizer_sign_in_wait_does_not_expire_or_hint_at_the_retry_floor() {
    use super::super::tests::{key, replica};

    let key = key();
    let mut replica = replica(None);
    let mut watch = replica
        .subscribe("desktop".into(), &json!({"sessions":[key]}))
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    let floor = NOW + 300_000;
    let mut projection = fixture_projection();
    projection.wait = Some((Party::Person, floor));
    TEST_NOW_MS
        .scope(NOW, async {
            replica.update_projection(unchanged_delta(), Some(projection.clone()));
            let _ = watch.recv().now_or_never().unwrap().unwrap().unwrap();
            assert_eq!(status(&mut replica, &key)["on"], "person");
            assert!(replica.summarizers.deadlines.is_empty());
        })
        .await;
    TEST_NOW_MS
        .scope(floor, async {
            replica.summarizers.expire(floor, &mut replica.watches);
            let row = status(&mut replica, &key);
            assert_eq!(row["state"], "waiting");
            assert_eq!(row["on"], "person");
            assert!(row.get("until_ms").is_none());
            assert!(replica.summarizers.deadlines.is_empty());
            assert!(watch.recv().now_or_never().is_none());

            projection.wait = Some((Party::Account, floor + 1_000));
            replica.update_projection(unchanged_delta(), Some(projection.clone()));
            assert_eq!(status(&mut replica, &key)["on"], "account");
            assert!(watch.recv().now_or_never().is_some());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summarizer_wait_expiry_hints_but_failure_pause_is_not_a_wall_clock_timer() {
    use super::super::tests::{key, replica};
    TEST_NOW_MS
        .scope(NOW, async {
            let key = key();
            let mut replica = replica(None);
            let mut watch = replica
                .subscribe("desktop".into(), &json!({"sessions":[key]}))
                .unwrap();
            assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
            let mut projection = fixture_projection();
            projection.saved.legacy_pause = Some(NOW + 5);
            projection.wait = Some((Party::Account, NOW + 10));
            replica.update_summarizer(&key, projection.clone());
            assert_eq!(status(&mut replica, &key)["state"], "waiting");
            replica.summarizers.expire(NOW + 5, &mut replica.watches);
            assert!(watch.recv().now_or_never().is_none());
            replica.summarizers.expire(NOW + 10, &mut replica.watches);
            assert_eq!(
                watch.recv().now_or_never().unwrap().unwrap().unwrap()["sessions"],
                json!([key])
            );
            TEST_NOW_MS
                .scope(NOW + 10, async {
                    assert_eq!(status(&mut replica, &key)["state"], "paused");
                    assert!(status(&mut replica, &key).get("until_ms").is_none());
                })
                .await;
        })
        .await;
}

#[tokio::test]
#[ignore = "manual read-cost measurement, not a timing assertion"]
async fn measure_summarizer_read_with_sixty_thousand_messages() {
    use super::super::tests::{fixture, save_fixture};
    use std::time::Instant;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let mut snapshot = fixture();
    let key = snapshot.key.clone();
    snapshot.base = 59_001;
    snapshot.newest = 60_000;
    snapshot.messages = (59_001..=60_000).map(|ordinal| {
        let mid = format!("m{ordinal}");
        (mid.clone(), Arc::new(Message {
            ordinal, at_ms: ordinal,
            row: json!({"message_id":mid,"state":"raw","parts":{"tagged":1,"stamped":0,"dropped":0}}).into(),
        }))
    }).collect();
    save_fixture(&store, &snapshot, None);
    let summaries: Vec<_> = (1..=59_000)
        .map(|ordinal| IndexRow {
            mid: format!("m{ordinal}"),
            ordinal,
            at_ms: ordinal,
        })
        .collect();
    store.save_app_index(&key, &summaries, None).unwrap();
    store.save(&key, &saved_checkpoint()).unwrap();
    let loaded = AppRead::new(Some(path.clone()), None);
    loaded.activate(&key).await;
    assert_eq!(cache_stats(&loaded).await, (1, 1));
    let freed = AppRead::new(Some(path), None);
    let request = json!({"session":key,"section":"summarizer"});

    for (name, app) in [("loaded", &loaded), ("freed", &freed)] {
        let first = app
            .read("session_data.read", request.clone())
            .await
            .unwrap();
        assert_eq!(first["row"]["summarizer"]["unsummarized_messages"], 1000);
        let mut micros = Vec::new();
        for _ in 0..2000 {
            let started = Instant::now();
            std::hint::black_box(
                app.read("session_data.read", request.clone())
                    .await
                    .unwrap(),
            );
            micros.push(started.elapsed().as_secs_f64() * 1_000_000.0);
        }
        micros.sort_by(f64::total_cmp);
        eprintln!(
            "{name}: {} reads, median {:.1} µs, p95 {:.1} µs",
            micros.len(),
            micros[1000],
            micros[1900]
        );
    }
    assert_eq!(
        cache_stats(&freed).await,
        (0, 0),
        "cold reads never load transcript rows"
    );
}

#[tokio::test]
#[ignore = "manual read-cost measurement, not a timing assertion"]
async fn measure_summarizer_read_with_large_saved_state() {
    use std::time::Instant;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    let key = SessionRef::new("measure", "fixture", "status");
    let request = json!({"session":key,"section":"summarizer"});
    store.save(&key, &saved_checkpoint()).unwrap();
    for padding in [1_000_000, 8_000_000] {
        conn.execute(
            "UPDATE sessions SET state=json_set(state,'$.fixture_padding',?1)",
            ["x".repeat(padding)],
        )
        .unwrap();
        let bytes: i64 = conn
            .query_row("SELECT length(state) FROM sessions", [], |row| row.get(0))
            .unwrap();
        let mut cold = Vec::new();
        let mut warm = Vec::new();
        for _ in 0..30 {
            let app = AppRead::new(Some(path.clone()), None);
            // Exclude the Replica thread's startup from the first request.
            assert_eq!(cache_stats(&app).await, (0, 0));
            let at = Instant::now();
            let answer = app
                .read("session_data.read", request.clone())
                .await
                .unwrap();
            cold.push(at.elapsed().as_secs_f64() * 1_000_000.0);
            assert_eq!(answer["row"]["summarizer"]["unsummarized_messages"], 1000);
            for _ in 0..20 {
                let at = Instant::now();
                let answer = app
                    .read("session_data.read", request.clone())
                    .await
                    .unwrap();
                warm.push(at.elapsed().as_secs_f64() * 1_000_000.0);
                assert_eq!(answer["row"]["summarizer"]["unsummarized_messages"], 1000);
            }
            assert_eq!(cache_stats(&app).await, (0, 0));
        }
        for (case, mut samples) in [("cold", cold), ("warm", warm)] {
            samples.sort_by(f64::total_cmp);
            eprintln!(
                "{bytes} bytes {case}: {} reads median {:.1} µs, p95 {:.1} µs",
                samples.len(),
                samples[samples.len() / 2],
                samples[samples.len() * 95 / 100]
            );
        }
    }
}
