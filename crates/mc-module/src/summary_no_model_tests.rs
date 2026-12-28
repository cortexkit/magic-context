//! The summarizer's status names why a run had no model, and only that.

use super::*;
use crate::summary::run::account_wait_send_tests::{job, Answer, Client as SendClient};

const SENTENCE: &str = "The pay-per-use key for \"fixture\" is used only when a model is named.";

fn no_route(message: &str, detail: serde_json::Value) -> crate::routing::RouteError {
    crate::routing::RouteError {
        code: "no_route".into(),
        message: message.into(),
        detail: Some(detail),
    }
}

/// A summary run that routing refuses after `asked` models, ended on the
/// session.
async fn refused(session: &mut Session, asked: usize, error: crate::routing::RouteError) {
    let (_, client, settings) = ready();
    let sender = SendClient::new(Answer::RunEndsFinal).with_route_refusal_after(asked, error);
    let result = run::run(&sender, None, &job()).await;
    assert!(result.is_err());
    session.summarizing = true;
    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
}

fn row_at(session: &mut Session, now: i64) -> serde_json::Value {
    session.app_update();
    session.app_refresh_summarizer_checkpoint();
    session.summarizer_projection().row(now)["summarizer"].clone()
}

fn row(session: &mut Session) -> serde_json::Value {
    row_at(session, now_ms())
}

fn untimed() -> serde_json::Value {
    json!({"reason": "no_available_model"})
}

#[tokio::test]
async fn a_paused_chat_names_routings_newest_refusal() {
    let (mut session, _, _) = ready();
    refused(&mut session, 0, no_route(SENTENCE, untimed())).await;
    let paused = row(&mut session);
    assert_eq!(paused["state"], "paused");
    assert_eq!(
        paused["cause"],
        json!({
            "code": "no_model",
            "message": SENTENCE,
            "causes": [{"code": "summary_without_model", "group": "other"}],
        })
    );

    refused(&mut session, 0, no_route("Add a key.", untimed())).await;
    assert_eq!(row(&mut session)["cause"]["message"], "Add a key.");
    refused(&mut session, 0, no_route("", untimed())).await;
    assert_eq!(
        row(&mut session)["cause"],
        json!({
            "code": "no_model",
            "causes": [{"code": "summary_without_model", "group": "other"}],
        })
    );
}

#[tokio::test]
async fn a_failure_that_is_not_a_missing_model_has_no_cause() {
    let unreachable = crate::routing::RouteError {
        code: "routing_unavailable".into(),
        message: "route.select: Io(\"/fixture/socket\")".into(),
        detail: None,
    };
    // The second one asked a model, which failed, before routing had no other.
    for (asked, error) in [(0, unreachable), (1, no_route(SENTENCE, untimed()))] {
        let (mut session, _, _) = ready();
        // The cause of an earlier try doesn't stay either.
        refused(&mut session, 0, no_route(SENTENCE, untimed())).await;
        refused(&mut session, asked, error).await;
        let row = row(&mut session);
        assert_eq!(row["state"], "paused", "{asked}");
        assert!(row.get("cause").is_none(), "{asked}: {row}");
    }
}

#[tokio::test]
async fn a_run_that_got_a_model_clears_the_cause() {
    let (mut session, client, settings) = ready();
    refused(&mut session, 0, no_route(SENTENCE, untimed())).await;
    assert!(row(&mut session).get("cause").is_some());
    session.summarizing = true;
    let running = row(&mut session);
    assert_eq!(running["state"], "running");
    assert!(running.get("cause").is_none());
    session
        .summary_finished(
            &client,
            &settings,
            Ok(Some(run::Summarized {
                telemetry: None,
                validated: Default::default(),
                source: Default::default(),
                publication: None,
                continuation: None,
            })),
            now_ms(),
        )
        .await;
    // No message came since the failure, so its pause still holds.
    let row = row(&mut session);
    assert_eq!(row["state"], "paused");
    assert!(row.get("cause").is_none(), "{row}");
}

#[tokio::test]
async fn the_cause_ends_with_its_pause_and_with_the_summarizer() {
    let (mut session, _, _) = ready();
    refused(&mut session, 0, no_route(SENTENCE, untimed())).await;
    session.features.summarizer = false;
    let off = row(&mut session);
    assert_eq!(off["state"], "paused");
    assert!(off.get("cause").is_none(), "{off}");

    let (mut session, _, _) = ready();
    refused(&mut session, 0, no_route(SENTENCE, untimed())).await;
    // The hold after a failure ends by the time the newest message was
    // written.
    session.index.extend([Entry::new(
        19,
        "m19".to_owned(),
        Role::User,
        100_000,
        vec![],
    )]);
    assert_eq!(row(&mut session)["state"], "idle");
    // A pause that starts for another reason doesn't bring it back.
    session.drain.record_failure(100_000);
    let later = row(&mut session);
    assert_eq!(later["state"], "paused");
    assert!(later.get("cause").is_none(), "{later}");
}

#[tokio::test]
async fn a_wait_has_the_cause_only_when_routing_had_no_model_for_it() {
    let (mut session, _, _) = ready();
    let reset = now_ms() + 20 * 60_000;
    let timed = |reason: &str| json!({"reason": reason, "reset_at_ms": reset});
    refused(
        &mut session,
        0,
        no_route(SENTENCE, timed("no_available_model")),
    )
    .await;
    let waiting = row(&mut session);
    assert_eq!(waiting["state"], "waiting");
    assert_eq!(waiting["until_ms"], reset);
    assert_eq!(
        waiting["cause"],
        json!({
            "code": "no_model",
            "message": SENTENCE,
            "causes": [{"code": "summary_without_model", "group": "other"}],
        })
    );

    for (reason, on) in [
        ("quota_or_cooldown", "account"),
        ("concurrency_full", "capacity"),
    ] {
        refused(&mut session, 0, no_route(SENTENCE, timed(reason))).await;
        let row = row(&mut session);
        assert_eq!(row["on"], on);
        assert!(row.get("cause").is_none(), "{row}");
    }
}

#[tokio::test]
async fn a_second_turns_wait_hides_the_cause_only_while_it_lasts() {
    use crate::summary::account_wait::Cause;

    for cause in [Cause::AccountLimit, Cause::RunnerCapacity] {
        let (mut session, _, _) = ready();
        refused(&mut session, 0, no_route(SENTENCE, untimed())).await;
        let wait = AccountWait {
            cause,
            ..refusal(SendKind::TurnTwo)
        };
        let until = wait.until_ms;
        session.account_refused(wait);
        let waiting = row(&mut session);
        assert_eq!(waiting["state"], "waiting");
        assert!(waiting.get("cause").is_none(), "{waiting}");
        let paused = row_at(&mut session, until);
        assert_eq!(paused["state"], "paused");
        assert_eq!(paused["cause"]["message"], SENTENCE);
    }
}

/// The refusal's own wait showed the cause; a second turn's wait that takes
/// its place is for something else.
#[tokio::test]
async fn a_second_turns_wait_in_place_of_the_refusals_own_has_no_cause() {
    let (mut session, _, _) = ready();
    let mut detail = untimed();
    detail["reset_at_ms"] = json!(now_ms() + 20 * 60_000);
    refused(&mut session, 0, no_route(SENTENCE, detail)).await;
    assert_eq!(row(&mut session)["cause"]["message"], SENTENCE);
    session.account_refused(AccountWait {
        cause: crate::summary::account_wait::Cause::RunnerCapacity,
        ..refusal(SendKind::TurnTwo)
    });
    let waiting = row(&mut session);
    assert_eq!(waiting["on"], "capacity");
    assert!(waiting.get("cause").is_none(), "{waiting}");
}
