use std::time::Duration;

use serde_json::json;

use super::*;
use crate::dreamer::plan::{select_reader, select_reader_before};
use crate::dreamer::run::tests::Client;

fn client(providers: &[&'static str], confining: &[&'static str]) -> Client {
    let mut client = Client::new(&[], &[]);
    client.providers = providers.to_vec();
    client.confining = confining.to_vec();
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    client
}

fn refuse(client: &Client, code: &str, times: usize) {
    client
        .reader_refusals
        .lock()
        .unwrap()
        .extend((0..times).map(|_| ClientError::refused(code, "refused")));
}

fn confined() -> Value {
    json!({"confine": "root"})
}

#[tokio::test(start_paused = true)]
async fn a_refused_confined_reader_is_unavailable_and_not_asked_for_openly() {
    // Another provider's open reader is no way out either.
    let client = client(&["aft", "code-reader"], &["aft"]);
    refuse(&client, "confine_requires_scoped_worker", 1);
    let refused = select_reader(&client, "/work").await.unwrap_err();
    assert!(refused.starts_with("no code-reading tools: "), "{refused}");
    assert!(
        refused.contains("aft: confine_requires_scoped_worker: refused"),
        "{refused}"
    );
    assert_eq!(*client.reader_params.lock().unwrap(), [confined()]);
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_cannot_describe_itself_is_unavailable() {
    let mut client = client(&["aft", "code-reader"], &[]);
    client.undescribed = vec!["aft"];
    let refused = select_reader(&client, "/work").await.unwrap_err();
    assert!(
        refused.contains("aft: role.describe: no answer"),
        "{refused}"
    );
    assert!(client.reader_params.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn another_confined_reader_can_follow_a_failed_one() {
    let mut client = client(&["aft", "code-reader"], &["code-reader"]);
    client.undescribed = vec!["aft"];
    let reader = select_reader(&client, "/work").await.unwrap();
    assert_eq!(reader.provider(), "code-reader");
    assert_eq!(*client.reader_params.lock().unwrap(), [confined()]);
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_cannot_confine_yet_is_waited_for() {
    let start = Instant::now();
    let client = client(&["aft"], &["aft"]);
    refuse(&client, "confine_policy_unavailable", 2);
    let reader = select_reader(&client, "/work").await.unwrap();
    assert_eq!(reader.item()["params"], confined());
    assert_eq!(
        *client.reader_params.lock().unwrap(),
        [confined(), confined(), confined()]
    );
    assert_eq!(start.elapsed(), Duration::from_secs(4));
}

#[tokio::test(start_paused = true)]
async fn the_wait_for_confinement_ends_at_the_deadline() {
    let start = Instant::now();
    let client = client(&["aft"], &["aft"]);
    refuse(&client, "confine_policy_unavailable", 100);
    let refused = select_reader_before(&client, "/work", Some(start + Duration::from_secs(5)))
        .await
        .unwrap_err();
    assert!(
        refused.contains("aft: confine_policy_unavailable: refused"),
        "{refused}"
    );
    assert!(start.elapsed() <= Duration::from_secs(5));
    assert!(client
        .reader_params
        .lock()
        .unwrap()
        .iter()
        .all(|params| *params == confined()));
}

/// The same module id can come back as a build that confines.
#[tokio::test(start_paused = true)]
async fn the_next_run_asks_the_provider_again() {
    let mut client = client(&["aft"], &[]);
    let open = select_reader(&client, "/work").await.unwrap();
    assert_eq!(open.item()["params"], json!({}));
    client.confining = vec!["aft"];
    let reader = select_reader(&client, "/work").await.unwrap();
    assert_eq!(reader.item()["params"], confined());
    assert_eq!(*client.described.lock().unwrap(), ["aft", "aft"]);
}
