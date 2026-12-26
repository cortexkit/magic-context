//! "Summarize history" on a chat whose only model has reached a spending
//! limit, through the module's own timer, command and app read.

use super::*;

const HOUR: i64 = 60 * MS_PER_MINUTE;
const RESET: i64 = EPOCH + 9 * HOUR;

fn assert_waits(row: &Value) {
    assert_eq!(row["state"], "waiting", "{row}");
    assert_eq!(row["on"], "spend_limit", "{row}");
    assert_eq!(row["until_ms"], RESET, "{row}");
    assert!(row.get("cause").is_none(), "{row}");
}

#[tokio::test(start_paused = true)]
async fn a_limited_wrapup_asks_every_hour_and_goes_on_once_the_limit_is_raised() {
    let f = Fixture::new(Mode::SpendLimit).await;
    let module = f.start().await;
    f.command(&module).await;
    assert_eq!(f.sends(), [0]);
    assert_waits(&f.status(&module).await);
    f.at(&module, HOUR - 1).await;
    assert_eq!(f.sends(), [0], "not before the hour is over");
    f.at(&module, HOUR).await;
    assert_eq!(f.sends(), [0, HOUR]);
    assert_waits(&f.status(&module).await);

    f.mode(Mode::Publish);
    f.at(&module, 2 * HOUR).await;
    assert_eq!(f.sends(), [0, HOUR, 2 * HOUR]);
    let done = f.status(&module).await;
    assert_eq!(done["wrapup"]["ended"], "finished", "{done}");
    assert_ne!(done["state"], "waiting", "{done}");
}

#[tokio::test(start_paused = true)]
async fn a_persons_new_request_asks_at_once() {
    let f = Fixture::new(Mode::SpendLimit).await;
    let module = f.start().await;
    f.command(&module).await;
    f.at(&module, 10 * MS_PER_MINUTE).await;
    assert_eq!(f.sends(), [0]);
    let facts = f.preview(&module).await.facts.unwrap();
    assert!(
        facts.iter().all(|fact| fact.label != "Waits for"),
        "the request waits for nothing: {facts:?}"
    );
    f.mode(Mode::Publish);
    f.command_named(&module, "try-again").await;
    f.idle(&module).await;
    assert_eq!(f.sends(), [0, 10 * MS_PER_MINUTE]);
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

#[tokio::test(start_paused = true)]
async fn a_restart_keeps_the_kind_of_wait_in_a_state_older_builds_can_read() {
    let f = Fixture::new(Mode::SpendLimit).await;
    let module = f.start().await;
    f.command(&module).await;
    let saved = serde_json::to_value(f.saved().wrapup_retry.unwrap()).unwrap();
    assert_eq!(saved["wait"], json!(["account", EPOCH + HOUR]));
    assert_eq!(saved["next"]["cause"], json!({"waiting": "account"}));

    let restarted = f.start().await;
    assert_eq!(f.sends(), [0]);
    assert_waits(&f.status(&restarted).await);
}
