//! A person's flush in a chat that never had a view: it makes the first
//! baseline when summaries wait for one, and only then.

use super::*;

fn fact(facts: &[wire::Fact], label: &str) -> f64 {
    facts
        .iter()
        .find(|fact| fact.label == label)
        .unwrap_or_else(|| panic!("no fact {label:?}: {facts:?}"))
        .data
        .value
        .unwrap()
}

/// The 24-message chat, each part numbered as the runner numbers them, so a
/// queued drop can land.
fn ready() -> (Session, Client, Settings) {
    let (mut session, client, settings) = wrapup::ready();
    let mut entries = session.index.entries().to_vec();
    for entry in &mut entries {
        entry.parts[0].tag = Some(entry.ordinal);
    }
    session.index = Default::default();
    session.index.extend(entries);
    (session, client, settings)
}

async fn flush(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    preview: &wire::Preview,
) -> wire::RunReply {
    let request = wire::ModuleRunRequest::new(
        preview_request(session, "flush"),
        preview.version.clone(),
        "first-baseline",
    );
    session
        .command_run(client, settings, &request)
        .await
        .unwrap()
}

#[tokio::test]
async fn flush_shows_the_summaries_of_a_chat_that_never_had_a_view() {
    let (mut session, client, settings) = ready();
    wrapup::schedule(&mut session, &client, &settings, 4).await;
    wrapup::publish(&mut session, &client, &settings, 1, 21).await;
    assert!(client.offered.lock().unwrap().is_empty());
    assert!(session.baseline.is_none());
    session.queued.insert(("m21".into(), "p".into()));

    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert!(shown.available, "{shown:?}");
    assert!(
        shown
            .effect
            .as_deref()
            .unwrap()
            .starts_with("Replaces the summarized messages with their summaries"),
        "{shown:?}"
    );
    assert!(session.baseline.is_none(), "a preview changes nothing");
    let reply = flush(&mut session, &client, &settings, &shown).await;
    assert_eq!(reply.outcome, "scheduled");

    let offered = client.offered.lock().unwrap().clone();
    assert_eq!(offered.len(), 1);
    assert!(offered[0]
        .edits
        .iter()
        .any(|edit| matches!(&edit.op, EditOp::Cut { through } if through == "m20")));
    assert!(offered[0].edits.iter().any(
        |edit| matches!(&edit.op, EditOp::Insert { message, .. } if message.id == head::M0_ID)
    ));
    assert!(session.baseline.is_some());
    assert!(!session.summary_unshown);

    // The run did what the preview said, number for number.
    let (said, done) = (shown.facts.unwrap(), reply.facts.unwrap());
    assert_eq!(fact(&said, "Queued drops"), fact(&done, "Parts dropped"));
    assert_eq!(fact(&said, "Queued drops"), 1.0);
    assert_eq!(
        fact(&said, "Drops remove") + fact(&said, "Cleanup removes"),
        fact(&done, "Tokens removed")
    );
    let usable = pass::usable_window(&session.conditions) as f64;
    assert_eq!(
        (shown.figure.unwrap().value * usable).round(),
        fact(&done, "Prompt after")
    );
    assert!(
        fact(&said, "Rewrites once") > fact(&said, "Cleanup removes"),
        "the whole prompt is written again"
    );
}

#[tokio::test]
async fn flush_without_waiting_summaries_still_makes_no_baseline() {
    let (mut session, client, settings) = ready();
    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(shown.reason.as_deref(), Some("nothing_to_land"));

    // A queued drop lands without a history head.
    session.queued.insert(("m2".into(), "p".into()));
    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(
        shown.effect.as_deref(),
        Some("Lands queued drops and cleanup in one rebuild")
    );
    let reply = flush(&mut session, &client, &settings, &shown).await;
    assert_eq!(reply.outcome, "scheduled");
    assert!(session.baseline.is_none());
    let offered = client.offered.lock().unwrap().clone();
    assert!(!offered[0].edits.iter().any(|edit| head::is_head(&edit.op)));
}

#[tokio::test(start_paused = true)]
async fn worker_flush_does_not_promise_a_first_baseline_for_old_summaries() {
    let (mut session, client, settings) = ready();
    wrapup::schedule(&mut session, &client, &settings, 4).await;
    wrapup::publish(&mut session, &client, &settings, 1, 21).await;
    // The chat has summaries from its previous preset, but now runs as a worker.
    session.preset = crate::catalog::Preset::Worker;
    session.features.summarizer = false;
    session.queued.insert(("m2".into(), "p".into()));

    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(
        shown.effect.as_deref(),
        Some("Lands queued drops and cleanup in one rebuild"),
        "a worker's flush must not promise to show the old summaries"
    );
    assert_eq!(
        flush(&mut session, &client, &settings, &shown)
            .await
            .outcome,
        "scheduled"
    );
    let views = client.offered.lock().unwrap();
    assert_eq!(views.len(), 1);
    assert!(!views[0]
        .edits
        .iter()
        .any(|edit| head::is_head(&edit.op) || matches!(edit.op, EditOp::Cut { .. })));
}
