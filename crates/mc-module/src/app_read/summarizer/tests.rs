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
        }),
        head: Default::default(),
        rows: Vec::new(),
        reset_from: None,
        prune_before: None,
        summaries_changed: false,
        decisions: None,
        reverted: false,
    }
}

#[tokio::test(start_paused = true)]
async fn samples_v32() {
    use super::super::tests::{check_tagged_samples, key, replica, tagged_json_samples};

    TEST_NOW_MS.scope(NOW, async {
        let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        let mut samples = tagged_json_samples(&testdata.join("mc-app-read-samples-v31"));
        let key = key();
        let mut replica = replica(None);
        let base = fixture_projection();
        let wrapup = Wrapup { done_messages: 40, runs_done: 2, ..Wrapup::new(NOW - 40_000, 1, 70) };
        let fixtures = [
            ("idle", base.clone()),
            ("idle-counts-unknown", Projection::default()),
            ("running", Projection { running: true, ..base.clone() }),
            ("wrapup-running", Projection { running: true, saved: Saved { wrapup: Some(wrapup), ..base.saved.clone() }, ..base.clone() }),
            ("waiting-account", Projection { wait: Some((Party::Account, NOW + 60_000)), ..base.clone() }),
            ("waiting-person", Projection { wait: Some((Party::Person, NOW + 60_000)), ..base.clone() }),
            ("waiting-capacity", Projection { wait: Some((Party::Capacity, NOW + 30_000)), ..base.clone() }),
            ("paused", Projection { saved: Saved { pause_until_ms: Some(NOW + 30_000), ..base.saved.clone() }, ..base.clone() }),
            ("paused-until-passed", Projection { saved: Saved { pause_until_ms: Some(NOW - 30_000), ..base.saved.clone() }, ..base.clone() }),
            ("wrapup-finished", Projection { saved: Saved { wrapup: Some(finished()), ..base.saved.clone() }, ..base.clone() }),
            ("wrapup-stopped", Projection { saved: Saved { wrapup: Some(ended(Ending::HistoryChanged)), ..base.saved.clone() }, ..base.clone() }),
        ];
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

        let params = json!({"sessions":[key]});
        let mut watch = replica.subscribe("desktop".into(), &params).unwrap();
        assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
                replica.update_projection(unchanged_delta(), Some(base));
        let mut notice = watch.recv().now_or_never().unwrap().unwrap().unwrap();
        notice["cursor"] = json!("sample:1");
        let name = "watch-summarizer-change";
        let sample = json!({"name":name,"request":{"method":"context.watch","params":params},"response":notice});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
        check_tagged_samples(&testdata, "v32", samples);
    }).await;
}

fn saved_checkpoint() -> crate::store::Durable {
    crate::store::Durable {
        version: 42,
        wrapup_target: Some(crate::session::wrapup::Target {
            until: 901,
            last_mid: "target".into(),
        }),
        summarizer_status: Some(Saved {
            unsummarized_messages: Some(1000),
            unsummarized_tokens: Some(12_000),
            pause_until_ms: Some(246_810),
            wrapup: Some(Wrapup {
                done_messages: 110,
                runs_done: 2,
                ..Wrapup::new(123_456, 1, 900)
            }),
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
            AccountWait::of_routing_not_ready(&refusal(ROUTING_NOT_READY, json!({})), send, NOW)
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

#[tokio::test(start_paused = true)]
async fn summarizer_pre_user_before_setup_does_not_retire_a_finished_wrapup() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let key = SessionRef::new("rollback", "fixture", "status");
    let mut checkpoint = saved_checkpoint();
    checkpoint.wrapup_target = None;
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
                        projection.saved.pause_until_ms = Some(NOW - 1);
                    }
                    "wrapup" => {
                        projection.running = true;
                        projection.saved.pause_until_ms = None;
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
            projection.saved.pause_until_ms = Some(NOW + 5);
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
                    assert_eq!(status(&mut replica, &key)["until_ms"], NOW + 5);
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
