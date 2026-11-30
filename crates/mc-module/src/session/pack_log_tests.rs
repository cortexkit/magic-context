use super::*;
use crate::memory_categories::pack_state_tests::{context, reports, PROJECT};

const MESSAGE: &str = "ck-mc: session: memory pack state";

#[tokio::test]
async fn setup_logs_each_refusal_once_with_its_project_state_and_shared_reason() {
    for (state, expected) in reports() {
        let (mut session, client, mut route, request, settings) = fixture();
        route.project = Some(crate::route::Project {
            id: PROJECT.into(),
            root: String::new(),
        });
        session.set_memory_context(context(state, PROJECT));
        let features = session.features;
        let (_, logs) = crate::test_log::logged_async(async {
            session
                .setup(&client, &settings, &route, &request, features)
                .await;
            let next = notice(&session, 1, None);
            session.notice(&client, &settings, next).await;
            session
                .setup(&client, &settings, &route, &request, features)
                .await;
        })
        .await;
        let lines: Vec<_> = logs.lines().filter(|line| line.contains(MESSAGE)).collect();
        if let Some(reason) = expected["reason"].as_str() {
            assert_eq!(lines.len(), 1, "{state}: {logs}");
            assert!(
                lines[0].contains(&format!(
                    "session=s1 project={PROJECT} state={state} reason={reason}"
                )),
                "{}",
                lines[0]
            );
        } else {
            assert!(lines.is_empty(), "{logs}");
        }
    }
}

#[tokio::test]
async fn setup_logs_recovery_and_a_new_refusal_on_the_same_session() {
    let (mut session, client, route, request, settings) = fixture();
    let features = session.features;
    let (_, logs) = crate::test_log::logged_async(async {
        for state in ["blocked", "chosen", "blocked", "conflict", "conflict"] {
            // The production resolver freezes a choice. Replace only the
            // fixture's context to exercise a change without reopening the session.
            session.memory_context = None;
            session.set_memory_context(context(state, PROJECT));
            session
                .setup(&client, &settings, &route, &request, features)
                .await;
        }
    })
    .await;
    let states: Vec<_> = logs
        .lines()
        .filter(|line| line.contains(MESSAGE))
        .map(|line| {
            line.split(" state=")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
        })
        .collect();
    assert_eq!(
        states,
        ["blocked", "chosen", "blocked", "conflict"],
        "{logs}"
    );
}
