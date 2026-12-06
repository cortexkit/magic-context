//! The recorded samples of the service's wrap-up operations (`wrapup.start`,
//! `summarizer.read`, `summarizer.watch` and `summarizer.unwatch`), from
//! the real code, into `testdata/mc-harness-switch-samples-v2/`.

use super::wrapup_service_tests::{
    chat_params, cold_chat, settle_wrapup, transcript_named, wrapup_params,
};
use super::*;
use crate::session::wrapup_switch::SwitchWrapupRefusal;

const SAMPLES_V2: &str = "mc-harness-switch-samples-v2";

fn request(method: &str, params: &Value) -> Value {
    serde_json::from_slice(&wire::encode(method, params)).unwrap()
}

fn answered(method: &str, params: &Value, answer: &Value) -> Value {
    json!({
        "request": request(method, params),
        "reply": serde_json::from_slice::<Value>(&result_bytes(answer)).unwrap(),
    })
}

fn refused(method: &str, params: &Value, refusal: &Refusal) -> Value {
    json!({"request": request(method, params), "refusal": refusal})
}

/// A refusal this service's fixture cannot bring a chat into, recorded from
/// `wrapup_refusal`, which maps every reason the code gives to its answer.
fn from_table(why: SwitchWrapupRefusal, note: &str) -> Value {
    json!({
        "request": request(WRAPUP_START, &wrapup_params("switch-1")),
        "refusal": wrapup::wrapup_refusal(why),
        "note": note,
    })
}

/// Ask `wrapup.start` until it answers something else than `not_ready`
/// with `retry: true` (the bring-up still reading).
async fn settle_refusal(fixture: &Fixture, switch_id: &str) -> Refusal {
    settle_wrapup(fixture, switch_id).await.unwrap_err()
}

/// `value` with every number under a key ending in `_ms` set to 0 and every
/// `version` string set to `recorded`.
fn without_clock(mut value: Value) -> Value {
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if key.ends_with("_ms") && value.is_number() {
                        *value = 0.into();
                    } else if key == "version" && value.is_string() {
                        *value = "recorded".into();
                    } else {
                        walk(value);
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut value);
    value
}

/// With `MC_WRITE_HARNESS_SWITCH_SAMPLES` set the files are written (into
/// `MC_HARNESS_SWITCH_SAMPLES_V2_DIR` when that is set, for a checkout that
/// cannot be written); otherwise they must match byte for byte, with
/// `SHA256SUMS` over them and the README.
#[tokio::test]
async fn the_recorded_step_2_samples_are_what_the_code_answers() {
    let _serial = SERIAL.lock().await;
    let mut samples: Vec<(&str, Value)> = Vec::new();

    // A cold chat with 24 unsummarized messages: brought up and scheduled.
    let fixture = cold_chat().await;
    let params = wrapup_params("switch-1");
    let answer = settle_wrapup(&fixture, "switch-1").await.unwrap();
    assert_eq!(answer["outcome"], "scheduled");
    samples.push((
        "wrapup-start-scheduled.json",
        answered(WRAPUP_START, &params, &answer),
    ));
    // Read once the wrap-up's first run has ended: the test runner gives
    // it no model, so the wrap-up waits to try again. The clock's values
    // and the version (a digest over them) are set to fixed ones, so the
    // recording does not change from run to run.
    fixture.module.idle(&source()).await.unwrap();
    let read = fixture.call(SUMMARIZER_READ, &chat_params()).await.unwrap();
    let read = without_clock(read);
    samples.push((
        "summarizer-read.json",
        answered(SUMMARIZER_READ, &chat_params(), &read),
    ));
    let mut other_chat = wrapup_params("switch-1");
    other_chat["chat"]["session"] = "oc-other".into();
    let refusal = fixture.call(WRAPUP_START, &other_chat).await.unwrap_err();
    assert_eq!(refusal.code, REQUEST_CONFLICT);
    samples.push((
        "refusal-request-conflict.json",
        refused(WRAPUP_START, &other_chat, &refusal),
    ));

    // A chat with no message yet: nothing to summarize.
    let summarized = Fixture::with_summary(false);
    let page = transcript_named(0, "m");
    *summarized.lists.transcript.lock().unwrap() = Some(page);
    summarized
        .module
        .setup(route(source()), setup_request())
        .unwrap();
    summarized.module.idle(&source()).await.unwrap();
    let answer = settle_wrapup(&summarized, "switch-1").await.unwrap();
    assert_eq!(answer["outcome"], "nothing_to_do", "{answer}");
    samples.push((
        "wrapup-start-nothing-to-do.json",
        answered(WRAPUP_START, &params, &answer),
    ));

    // A chat this module holds no saved state of.
    let unknown = Fixture::with_summary(false);
    let refusal = settle_refusal(&unknown, "switch-1").await;
    assert_eq!(refusal.code, SESSION_UNKNOWN);
    samples.push((
        "refusal-session-unknown.json",
        refused(WRAPUP_START, &params, &refusal),
    ));

    // A chat that only ever used tools: no summarizer was ever set up.
    let tools = Fixture::with_summary(false);
    let _ = tools
        .module
        .tool_at(
            &route(source()),
            "ctx_reduce",
            json!({"drop": "1"}),
            false,
            std::time::Instant::now(),
        )
        .await;
    let refusal = settle_refusal(&tools, "switch-1").await;
    assert_eq!(
        (refusal.code.as_str(), &refusal.detail),
        (wrapup::SUMMARIZER_OFF, &None)
    );
    samples.push((
        "refusal-summarizer-off-never-set-up.json",
        refused(WRAPUP_START, &params, &refusal),
    ));

    // A chat whose preset has no summarizer.
    let disabled = Fixture::new();
    let refusal = settle_refusal(&disabled, "switch-1").await;
    assert_eq!(
        (refusal.code.as_str(), &refusal.detail),
        (wrapup::SUMMARIZER_OFF, &None)
    );
    samples.push((
        "refusal-summarizer-off-no-summarizer.json",
        refused(WRAPUP_START, &params, &refusal),
    ));

    // The runner refuses this module as the chat's summarizer.
    let suspended = cold_chat().await;
    let mut not_permitted = ClientError::refused(
        "compaction_not_permitted",
        "the caller is not this session's compaction provider",
    );
    not_permitted.detail = Some(json!({"reason": "provider_mismatch"}));
    suspended
        .lists
        .read_answers
        .lock()
        .unwrap()
        .push_back(Err(not_permitted));
    let refusal = settle_refusal(&suspended, "switch-1").await;
    assert_eq!(
        refusal.detail,
        Some(json!({"cause": "runner_refused", "reason": "provider_mismatch"}))
    );
    samples.push((
        "refusal-summarizer-off-runner-refused.json",
        refused(WRAPUP_START, &params, &refusal),
    ));

    // The transcript read failed: a repeat helps.
    let failed = cold_chat().await;
    failed
        .lists
        .read_answers
        .lock()
        .unwrap()
        .push_back(Err(ClientError::refused(
            "transient",
            "content_unreadable: the host did not answer",
        )));
    let refusal = failed.call(WRAPUP_START, &params).await.unwrap_err();
    assert_eq!(refusal.detail, Some(json!({"retry": true})));
    samples.push((
        "refusal-not-ready-retry.json",
        refused(WRAPUP_START, &params, &refusal),
    ));

    // Another operation of this module holds the chat: a harness switch's
    // check, and an install from another computer.
    let held = Fixture::new();
    let _hold = held
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-synthetic".to_owned())],
            SwitchKind::Check,
            &destination(),
        )
        .unwrap();
    let refusal = held.call(WRAPUP_START, &params).await.unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD);
    samples.push((
        "refusal-chat-held.json",
        refused(WRAPUP_START, &params, &refusal),
    ));
    let installing = Fixture::new();
    installing
        .module
        .journal()
        .change(|contents| {
            contents
                .session_mut("broca", "opencode2", "oc-synthetic")
                .moving = Some(crate::agent_data::journal::Moving {
                cut: "0123456789abcdef0123456789abcdef".into(),
                state: crate::agent_data::journal::MovingState::Frozen,
            });
        })
        .unwrap();
    let install_refusal = installing.call(WRAPUP_START, &params).await.unwrap_err();
    assert_eq!(install_refusal, refusal);
    // A retire of the chat's agent is deciding whether to delete the chat:
    // held, and the hold ends within the retire's round.
    let deciding = Fixture::new();
    deciding
        .gate()
        .hold_retired("oc-synthetic", crate::agent_data::gate::Retired::Deciding);
    let refusal = deciding.call(WRAPUP_START, &params).await.unwrap_err();
    assert_eq!(refusal.detail, Some(json!({"cause": "retire_deciding"})));
    samples.push((
        "refusal-chat-held-retire-deciding.json",
        refused(WRAPUP_START, &params, &refusal),
    ));

    // The chat's own harness move started and did not finish, then
    // finished.
    let moving = Fixture::new();
    assert_eq!(
        super::settle(&moving, MOVE_CHECK, &forward("switch-m")).await,
        Ok(ok_check())
    );
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(|| {
        crate::move_in::tests::crash_after_phase("runner/state_save")
    }));
    let stopped = super::settle(&moving, MOVE_RUN, &forward("switch-m"))
        .await
        .unwrap_err();
    assert_eq!(stopped.code, MOVE_INCOMPLETE);
    let refusal = moving.call(WRAPUP_START, &params).await.unwrap_err();
    assert_eq!(refusal.code, crate::agent_data::SESSION_MOVING);
    samples.push((
        "refusal-session-moving.json",
        refused(WRAPUP_START, &params, &refusal),
    ));
    assert_eq!(
        super::settle(&moving, MOVE_RUN, &forward("switch-m"))
            .await
            .unwrap()["state"],
        "done"
    );
    let refusal = moving
        .call(WRAPUP_START, &wrapup_params("switch-2"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, crate::agent_data::SESSION_MOVED);
    samples.push((
        "refusal-session-moved.json",
        refused(WRAPUP_START, &wrapup_params("switch-2"), &refusal),
    ));

    // States the fixture cannot reach, recorded from `wrapup_refusal`.
    samples.push((
        "refusal-not-ready-transcript-behind.json",
        from_table(
            SwitchWrapupRefusal::TranscriptBehind,
            "recorded from wrapup_refusal, which maps every reason to its answer: the runner's transcript no longer holds the summarized history",
        ),
    ));
    samples.push((
        "refusal-no-safe-boundary.json",
        from_table(
            SwitchWrapupRefusal::NoSafeBoundary,
            "recorded from wrapup_refusal, which maps every reason to its answer: with keep 0 the cut is after the newest message, so this module does not give it today",
        ),
    ));

    // The watch's hint and the unwatch answer, as the transport sends them.
    let chat: Chat = serde_json::from_value(chat_params()["chat"].clone()).unwrap();
    samples.push((
        "summarizer-watch-hint.json",
        json!({
            "request": request(SUMMARIZER_WATCH, &chat_params()),
            "hint": serde_json::from_slice::<Value>(&hint_bytes(&chat)).unwrap(),
        }),
    ));
    samples.push((
        "summarizer-unwatch.json",
        json!({
            "request": request(SUMMARIZER_UNWATCH, &chat_params()),
            "reply_when_watching": serde_json::from_slice::<Value>(&wrapup::unwatch_bytes(true)).unwrap(),
            "reply_when_not_watching": serde_json::from_slice::<Value>(&wrapup::unwatch_bytes(false)).unwrap(),
        }),
    ));

    let root = std::env::var_os("MC_HARNESS_SWITCH_SAMPLES_V2_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata")
                .join(SAMPLES_V2)
        });
    let write = std::env::var_os("MC_WRITE_HARNESS_SWITCH_SAMPLES").is_some();
    if write {
        std::fs::create_dir_all(&root).unwrap();
    }
    let mut names = vec!["README.md"];
    for (name, value) in &samples {
        let body = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
        let path = root.join(name);
        if write {
            std::fs::write(&path, &body).unwrap();
        } else {
            assert_eq!(
                std::fs::read_to_string(&path).unwrap_or_default(),
                body,
                "{name} differs from what the code answers; write the samples again"
            );
        }
        names.push(*name);
    }
    names.sort_unstable();
    let sums: String = names
        .iter()
        .map(|name| {
            format!(
                "{:x}  {name}\n",
                Sha256::digest(std::fs::read(root.join(name)).unwrap())
            )
        })
        .collect();
    let path = root.join("SHA256SUMS");
    if write {
        std::fs::write(&path, &sums).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), sums);
    let mut present: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "SHA256SUMS")
        .collect();
    present.sort_unstable();
    assert_eq!(present, names);
}
