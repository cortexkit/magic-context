//! A person's flush in a chat without a baseline makes one if it has
//! something to show, but does not bypass the holds on a rebuild.

use super::super::{head_bytes_tests::execute, pack_follow_head_tests::coding_context};
use super::memory_changes::{project_store, PROJECT_MEMORY};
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
    let dir = tempfile::tempdir().unwrap();
    memory_changes::project_store(&mut session, dir.path());
    execute(&session, memory_changes::PROJECT_MEMORY);

    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert!(shown.available, "{shown:?}");
    // The chat's first head brings the memory, which didn't change for it.
    assert_eq!(
        shown.effect.as_deref(),
        Some("Replaces the summarized messages with their summaries and lands queued drops in one rebuild")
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
        fact(&said, "Drops remove") + fact(&said, "Summaries replace"),
        fact(&done, "Tokens removed")
    );
    let usable = pass::usable_window(&session.conditions) as f64;
    assert_eq!(
        (shown.figure.unwrap().value * usable).round(),
        fact(&done, "Prompt after")
    );
    assert!(
        fact(&said, "Rewrites once") > fact(&said, "Summaries replace"),
        "the whole prompt is written again"
    );
}

/// A chat that has its head and then gets another summary, of its messages 21
/// and 22.
async fn with_later_summary() -> (Session, Client, Settings) {
    let (mut session, client, settings) = ready();
    wrapup::schedule(&mut session, &client, &settings, 4).await;
    wrapup::publish(&mut session, &client, &settings, 1, 21).await;
    let shown = preview(&mut session, &client, &settings, "flush").await;
    flush(&mut session, &client, &settings, &shown).await;
    wrapup::publish(&mut session, &client, &settings, 21, 23).await;
    assert!(session.baseline.is_some() && session.summaries_await_view());
    (session, client, settings)
}

/// The preview of a chat whose new summary waits, with `memory` also its
/// project's first memory, with `queued` also a drop.
pub(super) async fn later_summaries(memory: bool, queued: bool) -> wire::Preview {
    let (mut session, client, settings) = with_later_summary().await;
    let dir = tempfile::tempdir().unwrap();
    if memory {
        memory_changes::project_store(&mut session, dir.path());
        execute(&session, memory_changes::PROJECT_MEMORY);
    }
    if queued {
        session.queued.insert(("m24".into(), "p".into()));
    }
    preview(&mut session, &client, &settings, "flush").await
}

/// A message can be marked for removal and be summarized, too. It leaves the
/// chat once, so it is counted once.
#[tokio::test]
async fn a_drop_among_the_summarized_messages_is_counted_once() {
    let (mut session, client, settings) = with_later_summary().await;
    session.queued.insert(("m22".into(), "p".into()));
    let shown = preview(&mut session, &client, &settings, "flush").await;
    let request = wire::ModuleRunRequest::new(
        preview_request(&session, "flush"),
        shown.version.clone(),
        "later-summary",
    );
    let reply = session
        .command_run(&client, &settings, &request)
        .await
        .unwrap();
    assert_eq!(reply.outcome, "scheduled");
    let said: f64 = shown
        .facts
        .iter()
        .flatten()
        .filter(|fact| {
            matches!(
                fact.label.as_str(),
                "Summaries replace" | "Drops remove" | "Cleanup removes"
            )
        })
        .map(|fact| fact.data.value.unwrap())
        .sum();
    assert!(said > 0.0, "{shown:?}");
    assert_eq!(said, fact(&reply.facts.unwrap(), "Tokens removed"));
}

/// Summaries stand only for messages up to the cut. A repeated call after it
/// goes as cleanup.
#[tokio::test]
async fn cleanup_after_the_cut_is_not_counted_with_the_summaries() {
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
    let (mut session, client, settings) = with_later_summary().await;
    let call = |ordinal: u64, name: &str| {
        let tool = ToolPart::new(
            format!("c{ordinal}"),
            name,
            json!({"filePath": "notes.md"}),
            ToolStatus::Completed,
        )
        .with_output("tool result ".repeat(100))
        .with_output_bytes(1_200);
        let mut part = Part::new("p", PartBody::Tool(tool));
        part.tag = Some(ordinal);
        Entry::new(
            ordinal,
            format!("m{ordinal}"),
            Role::Assistant,
            ordinal,
            vec![part],
        )
    };
    let mut calls = vec![call(25, "read"), call(26, "read")];
    calls.extend((27..=30).map(|ordinal| call(ordinal, "bash")));
    session.index.extend(calls);
    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(
        shown.effect.as_deref(),
        Some("Replaces the summarized messages with their summaries and lands cleanup in one rebuild")
    );
    let facts = shown.facts.unwrap();
    assert_eq!(fact(&facts, "Summaries replace"), 200.0);
    assert!(fact(&facts, "Cleanup removes") > 200.0, "{facts:?}");
}

#[tokio::test]
async fn flush_names_a_later_summary_in_a_chat_that_has_its_head() {
    let labels = |shown: &wire::Preview| -> Vec<_> {
        let facts = shown.facts.as_ref().unwrap();
        facts.iter().map(|fact| fact.label.clone()).collect()
    };
    let shown = later_summaries(false, false).await;
    assert_eq!(
        shown.effect.as_deref(),
        Some("Replaces the summarized messages with their summaries in one rebuild")
    );
    // The two newly summarized messages, and nothing that isn't there.
    assert_eq!(labels(&shown), ["Summaries replace", "Rewrites once"]);

    let shown = later_summaries(true, false).await;
    assert_eq!(
        shown.effect.as_deref(),
        Some("Replaces the summarized messages with their summaries and shows the changed memories in one rebuild")
    );
    assert_eq!(
        labels(&shown),
        ["Memory changes", "Summaries replace", "Rewrites once"]
    );

    let shown = later_summaries(true, true).await;
    assert_eq!(
        shown.effect.as_deref(),
        Some("Replaces the summarized messages with their summaries, shows the changed memories and lands queued drops in one rebuild")
    );
    assert_eq!(
        labels(&shown),
        [
            "Memory changes",
            "Summaries replace",
            "Queued drops",
            "Drops remove",
            "Rewrites once"
        ]
    );
}

#[tokio::test]
async fn flush_with_nothing_to_show_still_makes_no_baseline() {
    let (mut session, client, settings) = ready();
    let dir = tempfile::tempdir().unwrap();
    project_store(&mut session, dir.path());
    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(shown.reason.as_deref(), Some("nothing_to_land"));

    // A queued drop lands without a history head.
    session.queued.insert(("m2".into(), "p".into()));
    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(
        shown.effect.as_deref(),
        Some("Lands queued drops in one rebuild")
    );
    let reply = flush(&mut session, &client, &settings, &shown).await;
    assert_eq!(reply.outcome, "scheduled");
    assert!(session.baseline.is_none());
    let offered = client.offered.lock().unwrap().clone();
    assert!(!offered[0].edits.iter().any(|edit| head::is_head(&edit.op)));
}

#[tokio::test]
async fn a_worker_gets_no_head_from_a_flush() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, client, settings) = ready();
    project_store(&mut session, dir.path());
    let first = session.index.entries()[0].clone();
    session.index = Default::default();
    session.index.extend([first]);
    execute(&session, PROJECT_MEMORY);

    session.features.summarizer = false;
    let worker = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(worker.reason.as_deref(), Some("nothing_to_land"));
    session.features.summarizer = true;
    assert!(
        preview(&mut session, &client, &settings, "flush")
            .await
            .available
    );
}

#[tokio::test]
async fn flush_after_an_empty_review_makes_the_first_head_for_memory_profile_docs_or_categories() {
    for (source, expected) in [
        ("memory", "Run the old gate."),
        ("profile", "Prefers short answers."),
        ("docs", "The layers."),
        ("categories", "</project-memory>"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, client, settings) = ready();
        project_store(&mut session, dir.path());
        let first = session.index.entries()[0].clone();
        session.index = Default::default();
        session.index.extend([first]);

        let empty = preview(&mut session, &client, &settings, "flush").await;
        assert_eq!(empty.reason.as_deref(), Some("nothing_to_land"));
        assert!(
            session.empty_head.is_none(),
            "the review must not cache an empty answer in the live chat"
        );
        match source {
            "memory" => execute(&session, PROJECT_MEMORY),
            "profile" => execute(&session, "INSERT INTO memories(id, level, owner_id, category,
                origin_category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                VALUES (1, 'global', 'self', 'mc:user-unsorted', 'USER_MEMORY',
                'Prefers short answers.', 'h1', 1, 1, 1, 1);"),
            "docs" => with_docs(&mut session, dir.path()),
            "categories" => session.set_memory_context(coding_context()),
            _ => unreachable!(),
        }

        let shown = preview(&mut session, &client, &settings, "flush").await;
        assert_eq!(
            shown.effect.as_deref(),
            Some("Shows this chat its project's memories and documents in one rebuild"),
            "{source}: {shown:?}"
        );
        assert!(
            session.baseline.is_none(),
            "the review must not build the live head"
        );
        assert_eq!(
            flush(&mut session, &client, &settings, &shown)
                .await
                .outcome,
            "scheduled",
            "{source}"
        );
        let offered = client.offered.lock().unwrap();
        assert_eq!(offered.len(), 1, "{source}");
        let text = offered[0]
            .edits
            .iter()
            .find_map(|edit| match &edit.op {
                EditOp::Insert { message, .. } if message.id == head::M0_ID => {
                    Some(message.texts.join("\n"))
                }
                _ => None,
            })
            .expect("flush should insert the first baseline");
        assert!(text.contains(expected), "{source}: {text}");
        if source == "categories" {
            assert!(
                text.contains(&session.memory_categories().guide().unwrap()),
                "{text}"
            );
        }
    }
}

#[tokio::test]
async fn a_flush_with_a_document_still_holds_below_the_move_or_numbers_floor_and_in_unmanaged_chats(
) {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, client, settings) = ready();
    with_docs(&mut session, dir.path());
    let actionable = preview(&mut session, &client, &settings, "flush").await;
    assert!(actionable.available);

    session.set_move_floor(Some((3, "m3")));
    session.numbers_refused = Some(MoveFloor {
        ordinal: 4,
        mid: "m4".into(),
    });
    for (reason, outcome) in [
        ("not_managed", "not_ready"),
        ("waiting_for_numbers_summary", "waiting_for_numbers_summary"),
        ("not_managed", "not_managed"),
    ] {
        let held = preview(&mut session, &client, &settings, "flush").await;
        assert_eq!(held.reason.as_deref(), Some(reason));
        assert_eq!(
            flush(&mut session, &client, &settings, &held).await.outcome,
            outcome
        );
        assert!(session.baseline.is_none());
        assert!(client.offered.lock().unwrap().is_empty());
        if session.move_floor.is_some() {
            session.set_move_floor(None);
        } else {
            session.numbers_refused = None;
            session.tools_only = true;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn worker_flush_does_not_promise_a_first_baseline_for_old_summaries() {
    let (mut session, client, settings) = ready();
    wrapup::schedule(&mut session, &client, &settings, 4).await;
    wrapup::publish(&mut session, &client, &settings, 1, 21).await;
    let dir = tempfile::tempdir().unwrap();
    with_docs(&mut session, dir.path());
    // The chat has summaries from its previous preset, but now runs as a worker.
    session.preset = crate::catalog::Preset::Worker;
    session.features.summarizer = false;
    session.queued.insert(("m2".into(), "p".into()));

    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(
        shown.effect.as_deref(),
        Some("Lands queued drops in one rebuild"),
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
