//! `cause` in the summarizer's row, and the sample set
//! `mc-app-read-summarizer-cause-v1`.

use super::super::tests::{check_samples, key, replica};
use super::*;
use crate::summary::account_wait::TEST_NOW_MS;
use futures_util::FutureExt;

const NOW: i64 = 1_800_000_000_000;
const SENTENCE: &str = "The pay-per-use key for \"example-provider\" could take this job, but it is used only when a model is named; this can be allowed in the AI Model Routing settings.";

fn no_model(message: &str, waits: bool) -> Option<NoModel> {
    let mut refusal = NoModel::of_refusal(&crate::routing::RouteError {
        code: "no_route".into(),
        message: message.into(),
        detail: Some(json!({"reason": "no_available_model"})),
    });
    refusal.as_mut().unwrap().waits = waits;
    refusal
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
fn only_a_pause_or_routings_own_wait_has_the_cause() {
    let named = Some(json!({"code": "no_model", "message": SENTENCE}));
    assert_eq!(cause(&paused()), named);
    assert_eq!(cause(&waiting()), named);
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
    silent.saved.no_model = no_model("", false);
    assert_eq!(cause(&silent), Some(json!({"code": "no_model"})));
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
    assert_eq!(
        cause(&cold),
        Some(json!({"code": "no_model", "message": SENTENCE}))
    );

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
                ("waiting", waiting()),
                ("cleared", cleared),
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
            check_samples(&testdata.join("mc-app-read-summarizer-cause-v1"), samples);
        })
        .await;
}
