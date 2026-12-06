//! `wrapup.start` through the service, on a chat no worker holds: the
//! bring-up's reads run in the chat's worker, the call answers `not_ready`
//! after five seconds while they run, and no second read starts.

use super::*;

fn wrapup_params(switch_id: &str) -> Value {
    json!({
        "switch_id": switch_id,
        "chat": {"harness": "opencode2", "session": "oc-synthetic", "runner": "thalamus"},
    })
}

/// The old chat has saved state and no worker. The first call starts its
/// worker, whose transcript read the runner holds: after five seconds (on
/// the paused clock) the call answers `not_ready` with `retry: true`, and so
/// does an identical call meanwhile. Both share the operation whose answer
/// becomes available when the read is released.
#[tokio::test(start_paused = true)]
async fn a_bring_up_still_reading_answers_not_ready_and_the_next_call_finds_it() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    fixture.lists.reads_open.send_replace(false);
    let mut started_work = None;
    for _ in 0..2 {
        let started = tokio::time::Instant::now();
        let (answer, work) =
            call_with_work(&fixture.module, WRAPUP_START, &wrapup_params("w1")).await;
        let refusal = answer.unwrap_err();
        if !zero_wait() {
            assert_eq!(started.elapsed(), WAIT);
        }
        assert_eq!(refusal.code, "not_ready", "{refusal:?}");
        assert_eq!(refusal.detail, Some(json!({"retry": true})));
        let work = work.expect("the request starts or joins the bring-up");
        if let Some(first) = &started_work {
            assert!(
                work.same_channel(first),
                "the second call started another bring-up"
            );
        } else {
            started_work = Some(work);
        }
    }
    // The worker's read may not have started yet (its restore can wait on a
    // blocking thread while the paused clock runs on); either way only one
    // read happens, counted once the runner answers.
    fixture.lists.reads_open.send_replace(true);
    let answer = work_answer(started_work.unwrap()).await;
    assert!(!pending(WRAPUP_START, &answer), "{answer:?}");
    assert_eq!(fixture.lists.reads.load(Ordering::SeqCst), 1, "{answer:?}");
}

/// A chat the module holds no saved state of is `session_unknown`, and a
/// chat a move holds gets the gate's word.
#[tokio::test]
async fn wrapup_start_refuses_an_unknown_or_held_chat() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::with_summary(false);
    let refusal = fixture
        .outcome(WRAPUP_START, &wrapup_params("w1"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, SESSION_UNKNOWN, "{refusal:?}");
    let fixture = Fixture::new();
    let _hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-synthetic".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    let refusal = fixture
        .call(WRAPUP_START, &wrapup_params("w2"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
}

/// A chat an agent-data move holds (an install from another computer, on
/// the chat's own runner or another runner of the same name) is refused
/// `chat_held` by `wrapup.start`, exactly as `move.check` refuses it, and
/// no worker is made for it.
#[tokio::test]
async fn wrapup_start_answers_an_agent_data_hold_as_a_check_does() {
    let _serial = SERIAL.lock().await;
    for runner in ["thalamus", "broca"] {
        let fixture = Fixture::new();
        fixture
            .module
            .journal()
            .change(|contents| {
                contents
                    .session_mut(runner, "opencode2", "oc-synthetic")
                    .moving = Some(crate::agent_data::journal::Moving {
                    cut: "0123456789abcdef0123456789abcdef".into(),
                    state: crate::agent_data::journal::MovingState::Frozen,
                });
            })
            .unwrap();
        let checked = fixture.call(MOVE_CHECK, &forward("c1")).await.unwrap_err();
        let wrapped = fixture
            .call(WRAPUP_START, &wrapup_params("w1"))
            .await
            .unwrap_err();
        assert_eq!(checked.code, CHAT_HELD, "{runner}: {checked:?}");
        assert_eq!(
            (wrapped.code.as_str(), &wrapped.detail),
            (checked.code.as_str(), &checked.detail),
            "{runner}"
        );
        assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
    }
}

/// From the moment the first `wrapup.start` is accepted until it has
/// answered, a different request under the same switch id is refused
/// `request_conflict` without running, and the identical request attaches
/// to the same work: one bring-up, one answer for both.
#[tokio::test(start_paused = true)]
async fn different_wrapup_requests_conflict_while_the_first_is_running() {
    let _serial = SERIAL.lock().await;
    let fixture = super::wrapup_service_tests::cold_chat().await;
    fixture.lists.reads_open.send_replace(false);
    let module = fixture.module.clone();
    let body = wire::encode(WRAPUP_START, &wrapup_params("same-switch"));
    let first = tokio::spawn(async move { crate::harness_switch::handle(&module, &body).await });
    // Busy until the first request's transcript read has started, so the
    // paused clock does not move meanwhile.
    while fixture.lists.reads.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    let mut different = wrapup_params("same-switch");
    different["chat"]["session"] = "oc-other".into();
    let refusal = fixture.call(WRAPUP_START, &different).await.unwrap_err();
    assert_eq!(refusal.code, REQUEST_CONFLICT, "{refusal:?}");
    // The refused request started nothing: only the first one's read.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert_eq!(fixture.lists.reads.load(Ordering::SeqCst), 1);
    fixture.lists.reads_open.send_replace(true);
    let first = first.await.unwrap();
    let answer = match first {
        Ok(answer) => answer,
        // The first call stopped waiting after five seconds of the paused
        // clock; the work goes on and the identical call finds its answer.
        Err(refusal) if refusal.code == "not_ready" => fixture
            .settle(WRAPUP_START, &wrapup_params("same-switch"))
            .await
            .unwrap(),
        Err(refusal) => panic!("{refusal:?}"),
    };
    assert_eq!(answer["outcome"], "scheduled", "{answer}");
    let reads = fixture.lists.reads.load(Ordering::SeqCst);
    assert_eq!(
        fixture
            .call(WRAPUP_START, &wrapup_params("same-switch"))
            .await,
        Ok(answer)
    );
    assert_eq!(
        fixture.lists.reads.load(Ordering::SeqCst),
        reads,
        "the repeat read nothing"
    );
    // Once the first has answered, the different request is still another
    // request under the same switch id.
    let refusal = fixture.call(WRAPUP_START, &different).await.unwrap_err();
    assert_eq!(refusal.code, REQUEST_CONFLICT);
}
