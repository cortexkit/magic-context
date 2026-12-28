//! "Summarize history" on a chat whose settings leave routing no model, with
//! its timed retries, and the same chat read from its saved state.

use super::*;

async fn asleep(f: &Fixture, now: i64) -> Value {
    crate::app_read::AppRead::new(Some(f.store.path.clone()), None)
        .summarizer_read_at(f.key(), now)
        .await
}

#[tokio::test(start_paused = true)]
async fn a_wrapup_without_a_model_says_so_until_a_retry_gets_one() {
    let cause = json!({
        "code": "no_model",
        "message": "fixture wait",
        "causes": [{"code": "summary_without_model", "group": "other"}],
    });
    let f = Fixture::new(Mode::NoModel).await;
    let module = f.start().await;
    f.command(&module).await;
    let first = f.status(&module).await;
    assert_eq!(first["state"], "paused");
    assert_eq!(first["until_ms"], EPOCH + MS_PER_MINUTE);
    assert_eq!(first["cause"], cause);
    let cold = asleep(&f, EPOCH).await;
    assert_eq!(cold["state"], "paused");
    assert_eq!(cold["cause"], cause);

    f.at(&module, MS_PER_MINUTE).await;
    assert_eq!(*f.script.waits.lock().unwrap(), [0, MS_PER_MINUTE]);
    let retried = f.status(&module).await;
    assert_eq!(retried["until_ms"], EPOCH + 6 * MS_PER_MINUTE);
    assert_eq!(retried["cause"], cause);

    f.mode(Mode::Publish);
    f.at(&module, 6 * MS_PER_MINUTE).await;
    let done = f.status(&module).await;
    assert_eq!(done["wrapup"]["ended"], "finished");
    assert!(done.get("cause").is_none(), "{done}");
    assert_eq!(f.saved().summarizer_status.unwrap().no_model, None);
}

#[tokio::test(start_paused = true)]
async fn a_wrapup_waiting_for_a_model_says_so_also_when_the_chat_is_asleep() {
    let f = Fixture::new(Mode::RouteUnavailable).await;
    let module = f.start().await;
    f.command(&module).await;
    let waiting = f.status(&module).await;
    assert_eq!(waiting["state"], "waiting");
    assert_eq!(waiting["on"], "capacity");
    assert_eq!(waiting["until_ms"], EPOCH + 12 * MS_PER_MINUTE);
    assert_eq!(waiting["cause"]["message"], "fixture wait");
    // Only the worker knows the wait's end; the saved wrap-up still pauses.
    let cold = asleep(&f, EPOCH).await;
    assert_eq!(cold["state"], "paused");
    assert_eq!(cold["cause"], waiting["cause"]);
}
