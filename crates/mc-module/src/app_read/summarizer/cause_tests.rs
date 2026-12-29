//! `cause` in the summarizer's row, and the sample set
//! `mc-app-read-summarizer-cause-v3`.

use super::super::tests::{check_samples, key, replica};
use super::*;
use crate::summary::account_wait::TEST_NOW_MS;
use futures_util::FutureExt;

const NOW: i64 = 1_800_000_000_000;
const SENTENCE: &str = "The pay-per-use key for \"example-provider\" could take this job, but it is used only when a model is named; this can be allowed in the AI Model Routing settings.";

/// The same reason as a code, as routing sends it.
fn reason() -> Value {
    json!({
        "code": "paid_use_not_allowed",
        "group": "permission",
        "values": {"provider": {"id": "example-provider"}},
    })
}

/// What an app reads for a refusal with that sentence and that reason.
fn named() -> Value {
    let mut routing = reason();
    routing["module"] = json!("striatum");
    json!({
        "code": "no_model",
        "message": SENTENCE,
        "causes": [{"code": "summary_without_model", "group": "other"}, routing],
    })
}

fn no_model(message: &str, waits: bool) -> Option<NoModel> {
    let mut refusal = NoModel::of_refusal(&crate::routing::RouteError {
        code: "no_route".into(),
        message: message.into(),
        detail: Some(json!({"reason": "no_available_model", "causes": [reason()]})),
    });
    refusal.as_mut().unwrap().waits = waits;
    refusal
}

/// What an older routing answers: a sentence at most, and no codes.
fn without_reason(message: &str) -> Option<NoModel> {
    NoModel::of_refusal(&crate::routing::RouteError {
        code: "no_route".into(),
        message: message.into(),
        detail: Some(json!({"reason": "no_available_model"})),
    })
}

/// A wrap-up whose run just had no model; its first retry is a minute away.
fn paused() -> Projection {
    let mut retry = Retry::default();
    retry.arm_fixture(NOW);
    Projection {
        saved: Saved {
            unsummarized_messages: Some(36),
            unsummarized_tokens: Some(41_200),
            paused: true,
            wrapup: Some(Wrapup::new(NOW - 2_000, 1, 30)),
            no_model: no_model(SENTENCE, false),
            ..Default::default()
        },
        retry: Some(retry),
        timer_live: true,
        ..Default::default()
    }
}

/// An ordinary summary that waits until the time routing named.
fn waiting() -> Projection {
    Projection {
        saved: Saved {
            unsummarized_messages: Some(36),
            unsummarized_tokens: Some(41_200),
            no_model: no_model(SENTENCE, true),
            ..Default::default()
        },
        wait: Some((Party::Capacity, NOW + 20 * 60_000)),
        ..Default::default()
    }
}

fn cause(projection: &Projection) -> Option<Value> {
    projection.row(NOW)["summarizer"].get("cause").cloned()
}

#[test]
fn a_lasting_own_app_hold_does_not_show_a_date_in_the_summary_row() {
    use crate::summary::account_wait::{AccountWait, SendKind};

    let wait = AccountWait::own_app_wait(
        "pi",
        "cost_unknown",
        "The model's cost is unknown.",
        None,
        SendKind::TurnOne,
        NOW,
    )
    .unwrap();
    let projection = Projection {
        wait: Some((wait.party(), wait.until_ms)),
        saved: Saved {
            no_model: wait.no_model.map(|note| *note),
            ..Saved::default()
        },
        ..Projection::default()
    };
    let row = &projection.row(NOW)["summarizer"];
    assert_eq!(row["state"], "waiting");
    assert_eq!(row["on"], "capacity");
    assert_eq!(row["cause"]["code"], "cost_unknown");
    assert!(row.get("until_ms").is_none());
    assert_eq!(projection.deadline(NOW), None);
}

fn placement() -> Projection {
    Projection {
        saved: Saved {
            unsummarized_messages: Some(36),
            unsummarized_tokens: Some(41_200),
            ..Default::default()
        },
        placement_hold_until_ms: Some(NOW + 10 * 60_000),
        ..Default::default()
    }
}

#[test]
fn placement_hold_is_a_pause_with_its_own_cause_until_its_ten_minutes_end() {
    let expected = Some(json!({
        "code": "spending_placement_changed",
        "message": "The earlier spending approval no longer covers this summary. The next one asks for the current cost.",
        "causes": [{"code": "summary_approval_changed", "group": "wait"}],
    }));
    let hold = placement();
    let row = hold.row(NOW)["summarizer"].clone();
    assert_eq!(row["state"], "paused");
    assert_eq!(row["until_ms"], NOW + 10 * 60_000);
    assert_eq!(row.get("cause"), expected.as_ref());
    assert!(row.get("on").is_none(), "no `on` on a paused row: {row}");

    // Even if a wait is also present, this reason is a pause, never a capacity wait.
    let with_wait = Projection {
        wait: Some((Party::Capacity, NOW + 20 * 60_000)),
        ..hold.clone()
    };
    assert_eq!(with_wait.row(NOW)["summarizer"]["state"], "paused");
    assert_eq!(
        with_wait.row(NOW)["summarizer"].get("cause"),
        expected.as_ref()
    );
    assert!(with_wait.row(NOW)["summarizer"].get("on").is_none());

    assert_eq!(
        hold.row(NOW + 10 * 60_000 - 1)["summarizer"].get("cause"),
        expected.as_ref()
    );
    let after = hold.row(NOW + 10 * 60_000);
    assert_eq!(after["summarizer"]["state"], "idle");
    assert!(after["summarizer"].get("cause").is_none());

    let running = Projection {
        running: true,
        ..hold
    };
    assert_eq!(running.row(NOW)["summarizer"]["state"], "running");
    assert!(running.row(NOW)["summarizer"].get("cause").is_none());
}

#[test]
fn placement_hold_is_read_from_the_store_by_a_cold_read() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let hold = placement();
    let durable = crate::store::Durable {
        summarizer_status: Some(hold.saved.clone()),
        drain: crate::summary::drain::Drain {
            placement_hold_until_ms: Some(NOW + 10 * 60_000),
            ..Default::default()
        },
        ..Default::default()
    };
    store.save(&key(), &durable).unwrap();
    let conn = Connection::open(&path).unwrap();
    let cold = load(&conn, &key()).unwrap();
    assert_eq!(
        cold.row(NOW)["summarizer"],
        placement().row(NOW)["summarizer"]
    );
    assert!(cold.row(NOW + 10 * 60_000)["summarizer"]
        .get("cause")
        .is_none());
}

#[tokio::test(start_paused = true)]
async fn a_placement_hold_notifies_watch_when_it_appears_changes_or_ends() {
    TEST_NOW_MS
        .scope(NOW, async {
            let mut without = placement();
            without.placement_hold_until_ms = None;
            one_update(without.clone(), placement()).await;
            one_update(placement(), without).await;

            let mut other = placement();
            other.placement_hold_until_ms = Some(NOW + 5 * 60_000);
            one_update(placement(), other).await;
        })
        .await;
}

#[test]
fn only_a_pause_or_routings_own_wait_has_the_cause() {
    assert_eq!(cause(&paused()), Some(named()));
    assert_eq!(cause(&waiting()), Some(named()));
    for party in [Party::Account, Party::Person] {
        let other = Projection {
            wait: Some((party, NOW + 1_000)),
            ..waiting()
        };
        assert_eq!(cause(&other), None, "{party:?}");
    }
    let running = Projection {
        running: true,
        ..paused()
    };
    assert_eq!(cause(&running), None);
    let idle = Projection {
        wait: None,
        ..waiting()
    };
    assert_eq!(idle.row(NOW)["summarizer"]["state"], "idle");
    assert_eq!(cause(&idle), None);

    let mut silent = paused();
    silent.saved.no_model = without_reason("");
    assert_eq!(
        cause(&silent),
        Some(json!({
            "code": "no_model",
            "causes": [{"code": "summary_without_model", "group": "other"}],
        }))
    );
}

#[test]
fn a_saved_cause_is_read_back_and_a_checkpoint_without_one_still_loads() {
    /// The checkpoint as builds before the cause read and write it.
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Before {
        unsummarized_messages: Option<u64>,
        unsummarized_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        paused: bool,
        wrapup: Option<Wrapup>,
    }

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let Projection { saved, retry, .. } = paused();
    let durable = crate::store::Durable {
        summarizer_status: Some(saved.clone()),
        wrapup_retry: retry,
        ..Default::default()
    };
    store.save(&key(), &durable).unwrap();
    assert_eq!(store.load(&key()), Some(durable));
    let conn = Connection::open(&path).unwrap();
    let cold = load(&conn, &key()).unwrap();
    assert_eq!(cold.row(NOW)["summarizer"]["state"], "paused");
    assert_eq!(cause(&cold), Some(named()));

    // A checkpoint from before the codes has the sentence alone.
    let sentence: NoModel = serde_json::from_value(json!({"message": SENTENCE})).unwrap();
    assert_eq!(Some(sentence), without_reason(SENTENCE));

    let old = Before {
        unsummarized_messages: Some(36),
        unsummarized_tokens: Some(41_200),
        paused: true,
        wrapup: saved.wrapup.clone(),
    };
    let without = Saved {
        no_model: None,
        ..saved.clone()
    };
    let old_text = serde_json::to_string(&old).unwrap();
    assert_eq!(serde_json::from_str::<Saved>(&old_text).unwrap(), without);
    assert_eq!(serde_json::to_string(&without).unwrap(), old_text);
    let new_text = serde_json::to_string(&saved).unwrap();
    assert_eq!(serde_json::from_str::<Before>(&new_text).unwrap(), old);
}

/// Subscribes to the chat, shows it `before`, then `after` twice, and
/// answers the one update the change to `after` sends.
async fn one_update(before: Projection, after: Projection) -> Value {
    let mut replica = replica(None);
    replica.update_summarizer(&key(), before);
    let mut watch = replica
        .subscribe("desktop".into(), &json!({"sessions": [key()]}))
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    let mut show = |projection: &Projection| {
        if replica.update_summarizer(&key(), projection.clone()) {
            replica.watches.changed(key());
        }
    };
    show(&after);
    let update = watch.recv().now_or_never().expect("an update");
    show(&after);
    assert!(
        watch.recv().now_or_never().is_none(),
        "the same cause again is no change"
    );
    update.unwrap().unwrap()
}

#[tokio::test(start_paused = true)]
async fn the_watch_reports_a_change_of_the_cause_alone_once() {
    TEST_NOW_MS
        .scope(NOW, async {
            for (mut before, after) in [(paused(), paused()), (waiting(), waiting())] {
                before.saved.no_model = None;
                let update = one_update(before.clone(), after.clone()).await;
                assert_eq!(update["sessions"], json!([key()]));
                let mut other = after.clone();
                other.saved.no_model = no_model("Another sentence.", other.wait.is_some());
                one_update(after.clone(), other).await;
                one_update(after, before).await;
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn samples_of_the_cause() {
    TEST_NOW_MS
        .scope(NOW, async {
            let mut samples = BTreeMap::new();
            let mut record = |name: &str, method: &str, params: &Value, result: Value| {
                let sample = json!({
                    "name": name,
                    "request": {"method": method, "params": params},
                    "response": {"result": result},
                });
                let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap());
                samples.insert(format!("{name}.json"), bytes.into_bytes());
            };
            let cleared = Projection {
                saved: Saved {
                    unsummarized_messages: Some(6),
                    unsummarized_tokens: Some(5_300),
                    ..Default::default()
                },
                ..Default::default()
            };
            let params = json!({"session": key(), "section": "summarizer"});
            for (name, projection) in [
                ("paused", paused()),
                ("paused-without-reason", {
                    let mut older = paused();
                    older.saved.no_model = without_reason(SENTENCE);
                    older
                }),
                ("waiting", waiting()),
                ("cleared", cleared),
                ("spending-placement-changed", placement()),
            ] {
                let mut replica = replica(None);
                replica.update_summarizer(&key(), projection);
                let mut result = replica.read("session_data.read", &params).unwrap();
                result["as_of_ms"] = json!(NOW);
                assert_eq!(
                    result["row"]["summarizer"].get("cause").is_some(),
                    name != "cleared"
                );
                record(
                    &format!("{name}.session-data.reply"),
                    "session_data.read",
                    &params,
                    result,
                );
            }

            let mut before = paused();
            before.saved.no_model = None;
            let mut update = one_update(before, paused()).await;
            // The cursor names the process that sent it.
            update["cursor"] = json!("abc:1");
            record(
                "changed.watch.update",
                "context.watch",
                &json!({"sessions": [key()]}),
                update,
            );
            let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
            check_samples(&testdata.join("mc-app-read-summarizer-cause-v3"), samples);
        })
        .await;
}
