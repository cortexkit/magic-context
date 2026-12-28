use super::*;
use crate::client::ClientError;
use std::time::Duration;
use tokio::time::advance;

pub(super) fn refusal(code: &str, retry_after_ms: Option<u64>) -> ClientError {
    let mut error = ClientError::refused(code, "the runner cannot number the cut yet");
    let mut detail = serde_json::json!({"cause": "index_mismatch"});
    if let Some(ms) = retry_after_ms {
        detail["retry_after_ms"] = ms.into();
    }
    error.detail = Some(detail);
    error
}

async fn omitted_notice(session: &mut Session, client: &Client, settings: &Settings, seq: u64) {
    let newest = client.entries.lock().unwrap().last().map(cursor);
    let request = notice(session, seq, newest);
    session.notice(client, settings, request).await;
}

#[tokio::test(start_paused = true)]
async fn refused_setup_read_blocks_twenty_notices_then_a_new_setup_probes_once() {
    let log = crate::test_log::capture();
    let dir = scratch_dir("runner-read-wait");
    let (mut session, client, route, mut setup, settings) = fixture();
    with_summary(&mut session, dir.path(), "b");
    let entries = vec![text(1, "a"), text(2, "b"), text(3, "c"), text(4, "d")];
    setup.newest = entries.last().map(cursor);
    *client.entries.lock().unwrap() = entries;
    // Every notice would get the same refusal if it sent a read.
    let denied = Err(refusal("transient", Some(1_000)));
    client
        .pages
        .lock()
        .unwrap()
        .extend(std::iter::repeat_n(denied, 21));
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    assert!(matches!(
        client.reads.lock().unwrap()[0].select,
        Select::Mids { .. }
    ));

    for seq in 1..=20 {
        omitted_notice(&mut session, &client, &settings, seq).await;
    }
    assert_eq!(
        client.reads.lock().unwrap().len(),
        1,
        "twenty notices reused the refusal"
    );
    assert!(!session.index_ready);
    let ride = RideRequest::new(Vec::new(), 1_000, session.conditions.clone());
    session.before_ride(&client, &ride).await;
    assert!(session.ride(&settings, &ride).is_none());
    assert!(session
        .pre_user(&settings, "Continue the work.", 0)
        .await
        .append
        .is_none());
    assert_eq!(client.reads.lock().unwrap().len(), 1);

    advance(Duration::from_millis(500)).await;
    {
        // The next Setup sees a fresh refusal and a different retry time.
        let mut pages = client.pages.lock().unwrap();
        pages.clear();
        pages.push_back(Err(refusal("transient", Some(2_000))));
    }
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    assert_eq!(
        client.reads.lock().unwrap().len(),
        2,
        "Setup must probe during a wait"
    );
    advance(Duration::from_millis(1_999)).await;
    omitted_notice(&mut session, &client, &settings, 1).await;
    assert_eq!(
        client.reads.lock().unwrap().len(),
        2,
        "the new refusal replaces the old deadline"
    );
    advance(Duration::from_millis(1)).await;
    omitted_notice(&mut session, &client, &settings, 2).await;
    let reads = client.reads.lock().unwrap();
    assert_eq!(reads.len(), 3);
    assert!(matches!(reads[2].select, Select::After { .. }));
    assert_eq!(session.index.cursor(), setup.newest);
    assert!(session.index_ready);
    assert_eq!(session.summaries.len(), 1);

    let logs = log.text();
    let waiting: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("waiting to retry a runner read"))
        .collect();
    assert_eq!(waiting.len(), 2, "{logs}");
    for (line, ms) in waiting.iter().zip([1000, 2000]) {
        for field in [
            "session=s1",
            "operation=\"session.entries\"",
            "cause=index_mismatch",
            "retry_at=",
        ] {
            assert!(line.contains(field), "missing {field}: {line}");
        }
        assert!(line.contains(&format!("retry_after_ms={ms}")), "{line}");
    }
    assert!(!logs.contains("runner operation failed"), "{logs}");
    assert!(!logs.contains("reconciling summaries failed"), "{logs}");
}

#[tokio::test(start_paused = true)]
async fn transient_refusal_without_retry_time_reads_on_every_notice() {
    let (mut session, client, _, _, settings) = fixture();
    *client.entries.lock().unwrap() = vec![text(1, "a")];
    for seq in 1..=20 {
        client
            .pages
            .lock()
            .unwrap()
            .push_back(Err(refusal("transient", None)));
        omitted_notice(&mut session, &client, &settings, seq).await;
    }
    assert_eq!(client.reads.lock().unwrap().len(), 20);
    assert!(!session.index_ready);
}

#[tokio::test(start_paused = true)]
async fn a_one_hour_retry_hint_allows_reads_at_ten_minutes() {
    let (mut session, client, _, _, settings) = fixture();
    *client.entries.lock().unwrap() = vec![text(1, "a")];
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("transient", Some(3_600_000))));
    omitted_notice(&mut session, &client, &settings, 1).await;
    advance(Duration::from_millis(599_999)).await;
    omitted_notice(&mut session, &client, &settings, 2).await;
    assert_eq!(client.reads.lock().unwrap().len(), 1);
    advance(Duration::from_millis(1)).await;
    omitted_notice(&mut session, &client, &settings, 3).await;
    assert_eq!(client.reads.lock().unwrap().len(), 2);
    assert_eq!(session.index.cursor(), Some(cursor(&text(1, "a"))));
}

#[tokio::test(start_paused = true)]
async fn a_retry_time_on_a_non_transient_refusal_does_not_hold_reads() {
    let (mut session, client, _, _, settings) = fixture();
    *client.entries.lock().unwrap() = vec![text(1, "a")];
    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("invalid_params", Some(10_000))));
    omitted_notice(&mut session, &client, &settings, 1).await;
    omitted_notice(&mut session, &client, &settings, 2).await;
    assert_eq!(client.reads.lock().unwrap().len(), 2);
    assert!(session.index_ready);
}

#[tokio::test(start_paused = true)]
async fn applied_view_and_entries_waits_are_independent() {
    let (mut session, client, route, mut setup, settings) = fixture();
    *client.entries.lock().unwrap() = vec![text(1, "a")];
    setup.newest = Some(cursor(&text(1, "a")));
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    client
        .applied_view_errors
        .lock()
        .unwrap()
        .push_back(refusal("transient", Some(10_000)));
    session.adopt_runner_view(&client).await;
    session.adopt_runner_view(&client).await;
    assert_eq!(*client.applied_view_reads.lock().unwrap(), 1);

    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("transient", Some(20_000))));
    session.restore_for_tools(&client).await;
    assert!(!session.index_ready);
    assert_eq!(
        client.reads.lock().unwrap().len(),
        2,
        "view wait must not hold entries"
    );
    advance(Duration::from_secs(10)).await;
    session.adopt_runner_view(&client).await;
    assert_eq!(
        *client.applied_view_reads.lock().unwrap(),
        2,
        "entries wait must not hold the view"
    );
}

#[tokio::test(start_paused = true)]
async fn background_search_gap_refusal_holds_the_foreground_and_other_gap_attempts() {
    let dir = scratch_dir("search-read-wait");
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let (mut session, client, _, _, settings) = fixture();
    let client = Arc::new(client);
    let entries = vec![text(1, "a"), text(2, "b"), text(3, "c"), text(4, "d")];
    session.index = Index::starting_at(3);
    session.index.extend(vec![entries[2].clone()]);
    *client.entries.lock().unwrap() = entries;
    let error = refusal("transient", Some(10_000));
    client.pages.lock().unwrap().push_back(Err(error.clone()));
    let worker =
        crate::search::background::Background::new(client.clone(), path, db.message_index.clone());
    let key = session.key().clone();
    worker.mark(&key, session.search_mark());
    assert_eq!(worker.idle(&key).await, Err(error.to_string()));

    omitted_notice(&mut session, &client, &settings, 1).await;
    assert!(!session.index_ready);
    advance(Duration::from_millis(9_999)).await;
    worker.mark(&key, session.search_mark());
    assert_eq!(worker.idle(&key).await, Err(error.to_string()));
    assert_eq!(client.reads.lock().unwrap().len(), 1);

    advance(Duration::from_millis(1)).await;
    worker.mark(&key, session.search_mark());
    worker.idle(&key).await.unwrap();
    assert_eq!(client.reads.lock().unwrap().len(), 2);
    assert_eq!(
        db.with_connection(|conn| crate::search::messages::watermark(conn, &key.session))
            .unwrap(),
        3
    );
}

#[tokio::test(start_paused = true)]
async fn recovery_tools_report_the_remaining_wait_without_sending_held_reads() {
    let (mut session, client, route, mut setup, settings) = fixture();
    let entries = vec![text(1, "a")];
    setup.newest = entries.last().map(cursor);
    *client.entries.lock().unwrap() = entries;
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    assert!(session.index_ready);

    let reduce = serde_json::json!({"drop": "99"});
    let expand = serde_json::json!({"message": 1});
    let denied = refusal("transient", Some(120_000));
    client.pages.lock().unwrap().push_back(Err(denied.clone()));
    let expected = |delay| {
        Err(format!(
            "session.read: {denied:?}\nThe runner cannot serve this read now; try again in about {delay}."
        ))
    };
    assert_eq!(
        session
            .tool(&client, &settings, "ctx_reduce", &reduce)
            .await,
        expected("2 minutes")
    );
    advance(Duration::from_millis(1_500)).await;
    assert_eq!(
        session
            .tool(&client, &settings, "ctx_expand", &expand)
            .await,
        expected("119 seconds")
    );
    advance(Duration::from_secs(118)).await;
    assert_eq!(
        session
            .tool(&client, &settings, "ctx_reduce", &reduce)
            .await,
        expected("1 second")
    );
    assert_eq!(client.reads.lock().unwrap().len(), 2);

    advance(Duration::from_millis(500)).await;
    assert!(session
        .tool(&client, &settings, "ctx_expand", &expand)
        .await
        .is_ok());
    assert_eq!(client.reads.lock().unwrap().len(), 3);

    client
        .pages
        .lock()
        .unwrap()
        .push_back(Err(refusal("transient", Some(3_600_000))));
    assert!(session
        .tool(&client, &settings, "ctx_expand", &expand)
        .await
        .unwrap_err()
        .ends_with("The runner cannot serve this read now; try again in about 10 minutes."));
    assert_eq!(client.reads.lock().unwrap().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn recovery_tools_keep_the_no_hint_error_text() {
    let (mut session, client, route, mut setup, settings) = fixture();
    let entries = vec![text(1, "a")];
    setup.newest = entries.last().map(cursor);
    *client.entries.lock().unwrap() = entries;
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    assert!(session.index_ready);

    let expected = "session.read: ClientError { message: \"the runner cannot number the cut yet\", code: Some(\"transient\") }";
    for (name, input) in [
        ("ctx_expand", serde_json::json!({"message": 1})),
        ("ctx_reduce", serde_json::json!({"drop": "99"})),
    ] {
        client
            .pages
            .lock()
            .unwrap()
            .push_back(Err(refusal("transient", None)));
        let log = crate::test_log::capture();
        assert_eq!(
            session.tool(&client, &settings, name, &input).await,
            Err(expected.to_owned())
        );
        if name == "ctx_expand" {
            crate::reads::test_support::assert_one_failure(
                &log.text(),
                "expand",
                "transient",
                "transient",
            );
        }
    }
    assert_eq!(client.reads.lock().unwrap().len(), 3);
}
