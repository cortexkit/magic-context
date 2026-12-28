use cortexkit_role_llm_runner::wire::read_reply;
use sha2::{Digest, Sha256};

use super::*;
use crate::dreamer::run::tests::Client;

fn child() -> Child {
    Child {
        session: cortexkit_role_compaction::read::SessionRef::new("runner", "host", "child"),
        payer: crate::client::Payer::Unnamed,
        project_root: Some("/project".into()),
    }
}

#[tokio::test(start_paused = true)]
async fn evidence_lookup_stops_after_twenty_pages() {
    let mut client = Client::new(&[], &[]);
    client.tool_calls_available = true;
    client.tool_calls_pages.lock().unwrap().extend(
        (1..=20).map(|cursor| {
            Ok(ToolCallsPage::new("run", vec![]).with_next(format!("opaque:{cursor}")))
        }),
    );
    let child = child();
    let (confirmed, logs) = crate::test_log::logged_async(super::confirmed(
        &client,
        &child,
        "run",
        Instant::now() + LOOKUP_TIMEOUT,
    ))
    .await;
    assert!(!confirmed);
    assert_eq!(client.tool_calls_requests.lock().unwrap().len(), 20);
    assert_eq!(logs.matches("reason=no_tool_result").count(), 1, "{logs}");
}

#[tokio::test(start_paused = true)]
async fn evidence_lookup_times_out_without_retrying() {
    let mut client = Client::new(&[], &[]);
    client.tool_calls_available = true;
    client.tool_calls_pending = true;
    let child = child();
    let start = Instant::now();
    let (confirmed, logs) = crate::test_log::logged_async(super::confirmed(
        &client,
        &child,
        "run",
        start + Duration::from_secs(5),
    ))
    .await;
    assert!(!confirmed);
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert_eq!(client.tool_calls_requests.lock().unwrap().len(), 1);
    assert_eq!(
        logs.matches("reason=tool_calls_failed").count(),
        1,
        "{logs}"
    );
}

const SAMPLES: &[(&str, &[u8], bool)] = &[
    (
        "run_tool_calls.reply.json",
        include_bytes!("../../../../mc-module/testdata/tool-routes-1201/run_tool_calls.reply.json"),
        true,
    ),
    (
        "interrupted_run_tool_calls.reply.json",
        include_bytes!("../../../../mc-module/testdata/tool-routes-1201/interrupted_run_tool_calls.reply.json"),
        false,
    ),
    (
        "run_tool_calls_answered_error.reply.json",
        include_bytes!(
            "../../../../mc-module/testdata/tool-routes-1201/run_tool_calls_answered_error.reply.json"
        ),
        false,
    ),
];

#[test]
fn runner_tool_call_fixture_hashes_match() {
    let manifest = include_str!("../../../../mc-module/testdata/tool-routes-1201/SHA256SUMS");
    assert_eq!(manifest.lines().count(), SAMPLES.len());
    for (name, bytes, _) in SAMPLES {
        assert!(
            manifest
                .lines()
                .any(|line| line == format!("{:x}  {name}", Sha256::digest(bytes))),
            "{name}"
        );
    }
}

#[test]
fn evidence_from_recorded_broca_tool_call_replies() {
    for (name, bytes, expected) in SAMPLES {
        let page: ToolCallsPage =
            read_reply(bytes).unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert_eq!(page_has_evidence(&page), *expected, "{name}");
    }
}

#[test]
fn evidence_ignores_unknown_members_and_does_not_require_routing_or_size() {
    let page: ToolCallsPage = read_reply(
        br#"{"result":{"run_id":"run","calls":[{
        "tool_call_id":"call","name":"test","args":{},"outcome":"succeeded","ordinal":1,
        "future_field":{"type":"image/png"}
    }]}}"#,
    )
    .unwrap();
    assert!(page_has_evidence(&page));
}
