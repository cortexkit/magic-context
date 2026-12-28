use super::super::head_bytes_tests::execute;
use super::*;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

pub(super) fn project_store(session: &mut Session, dir: &std::path::Path) {
    session.db = Some(Arc::new(
        ContextDb::create_for_tests(&dir.join("context.db")).unwrap(),
    ));
    session.project = Some(Project {
        id: "own".into(),
        root: dir.to_string_lossy().into(),
    });
}

pub(super) const PROJECT_MEMORY: &str = "INSERT INTO memories(id, level, owner_id, category,
    origin_category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
    VALUES (1, 'project', 'own', 'swe:project-rules', 'PROJECT_RULES',
    'Run the old gate.', 'h1', 1, 1, 1, 1);";

fn fact_labels(shown: &wire::Preview) -> Vec<&str> {
    shown
        .facts
        .iter()
        .flatten()
        .map(|fact| fact.label.as_str())
        .collect()
}

fn assert_one_memory_change(shown: &wire::Preview) {
    assert_eq!(
        fact_labels(shown),
        [
            "Memory changes",
            "Queued drops",
            "Drops remove",
            "Cleanup removes",
            "Rewrites once",
        ]
    );
    assert_eq!(
        serde_json::to_value(&shown.facts.as_ref().unwrap()[0]).unwrap(),
        json!({"label": "Memory changes", "value": 1.0, "unit": "count", "noun": "memory"}),
    );
}

fn confirm(session: &mut Session, view: &View) {
    session.settle_unconfirmed(Some(&view.applied()), &[]);
}

async fn run(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    shown: &wire::Preview,
) -> wire::RunReply {
    let request = wire::ModuleRunRequest::new(
        preview_request(session, "flush"),
        &shown.version,
        "flush-memories",
    );
    session
        .command_run(client, settings, &request)
        .await
        .unwrap()
}

#[test]
fn flush_names_only_what_it_removes() {
    use crate::session::user_commands::landing;
    assert_eq!(landing(true, true), Some("queued drops and cleanup"));
    assert_eq!(landing(true, false), Some("queued drops"));
    assert_eq!(landing(false, true), Some("cleanup"));
    assert_eq!(landing(false, false), None);
}

#[tokio::test]
async fn flush_counts_each_corrected_new_or_archived_memory_until_its_view_is_applied() {
    for (change, expected) in [
        (
            "UPDATE memories SET content = 'Run the new gate.' WHERE id = 1;",
            "Run the new gate.</updated>",
        ),
        (PROJECT_MEMORY, "Run the old gate.</added>"),
        (
            "UPDATE memories SET status = 'archived' WHERE id = 1;",
            "<removed id=\"1\" level=\"project\"/>",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, client, settings) = ready();
        project_store(&mut session, dir.path());
        session.features.summarizer = true;
        session.queued.clear();
        if change != PROJECT_MEMORY {
            execute(&session, PROJECT_MEMORY);
        }
        let initial = shown_head(&mut session, &settings);
        session.accept(initial.clone());
        confirm(&mut session, &initial);
        execute(&session, change);

        let shown = preview(&mut session, &client, &settings, "flush").await;
        assert_one_memory_change(&shown);
        assert_eq!(
            shown.effect.as_deref(),
            Some("Shows the changed memories in one rebuild")
        );
        assert_eq!(
            run(&mut session, &client, &settings, &shown).await.outcome,
            "scheduled"
        );
        let landed = client.offered.lock().unwrap()[0].clone();
        assert!(landed.edits.iter().any(|edit| matches!(&edit.op,
            EditOp::Insert { message, .. } if message.id == head::M1_ID && message.texts.join("\n").contains(expected)
        )), "{expected} missing from {:?}", landed.edits);

        // A second flush can land a new drop while the first view is still
        // waiting to be applied. Its review compares with the applied head.
        session.queued.insert(("old".into(), "p".into()));
        let pending = preview(&mut session, &client, &settings, "flush").await;
        assert_one_memory_change(&pending);
        assert_eq!(
            pending.effect.as_deref(),
            Some("Shows the changed memories and lands queued drops in one rebuild")
        );
        confirm(&mut session, &landed);
        let already_shown = preview(&mut session, &client, &settings, "flush").await;
        assert_eq!(
            fact_labels(&already_shown),
            [
                "Queued drops",
                "Drops remove",
                "Cleanup removes",
                "Rewrites once"
            ]
        );
        assert_eq!(
            already_shown.effect.as_deref(),
            Some("Lands queued drops and cleanup in one rebuild")
        );
    }
}

#[tokio::test]
async fn flush_confirmation_stales_when_memory_text_changes_without_changing_the_count() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, client, settings) = ready();
    project_store(&mut session, dir.path());
    session.features.summarizer = true;
    let initial = shown_head(&mut session, &settings);
    session.accept(initial.clone());
    confirm(&mut session, &initial);
    execute(&session, PROJECT_MEMORY);
    let shown = preview(&mut session, &client, &settings, "flush").await;
    assert_one_memory_change(&shown);
    execute(
        &session,
        "UPDATE memories SET content = 'Run the new gate.' WHERE id = 1;",
    );
    let changed = preview(&mut session, &client, &settings, "flush").await;
    assert_one_memory_change(&changed);
    assert_eq!(
        run(&mut session, &client, &settings, &shown).await.outcome,
        "preview_stale"
    );
    assert!(client.offered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn flush_of_a_chat_with_current_memories_ignores_hidden_edits_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, client, settings) = ready();
    project_store(&mut session, dir.path());
    session.features.summarizer = true;
    execute(&session, PROJECT_MEMORY);
    let initial = shown_head(&mut session, &settings);
    session.accept(initial.clone());
    confirm(&mut session, &initial);

    let before = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(
        fact_labels(&before),
        [
            "Queued drops",
            "Drops remove",
            "Cleanup removes",
            "Rewrites once"
        ]
    );
    assert_eq!(
        before.effect.as_deref(),
        Some("Lands queued drops and cleanup in one rebuild")
    );
    // Hide the previously visible row, and add another row from an unreadable category.
    execute(
        &session,
        "UPDATE memories SET category = 'not-installed:private', sensitive = 1,
        content = 'Private edit.' WHERE id = 1;
        INSERT INTO memories(id, level, owner_id, category, origin_category, content,
            normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, sensitive)
        VALUES (2, 'project', 'own', 'not-installed:private', 'PROJECT_RULES',
            'Private new row.', 'h2', 2, 2, 2, 2, 1);",
    );
    let hidden = preview(&mut session, &client, &settings, "flush").await;
    assert_eq!(
        serde_json::to_vec(&hidden).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );
}

/// The tagged sample set `mc-user-commands-flush-memory-v1`: what Flush says
/// about changed memories and about a chat's first head, and a "Summarize
/// history" that finds nothing to do only when it runs. Regenerate with
/// `MC_UPDATE_USER_COMMAND_SAMPLES=1`, or set `MC_FLUSH_MEMORY_SAMPLES_DIR` to
/// a writable folder when the checkout is read-only.
#[tokio::test]
async fn flush_with_memories_records_its_samples() {
    let mut samples = BTreeMap::new();
    for (name, queued) in [
        ("flush-preview-memory-changes.json", false),
        ("flush-preview-memory-changes-and-drops.json", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, client, settings) = ready();
        project_store(&mut session, dir.path());
        session.features.summarizer = true;
        session.queued.clear();
        execute(&session, PROJECT_MEMORY);
        let initial = shown_head(&mut session, &settings);
        session.accept(initial.clone());
        confirm(&mut session, &initial);
        execute(
            &session,
            "UPDATE memories SET content = 'Run the new gate.' WHERE id = 1;",
        );
        if queued {
            session.queued.insert(("old".into(), "p".into()));
        }
        let shown = preview(&mut session, &client, &settings, "flush").await;
        samples.insert(name, serde_json::to_value(shown).unwrap());
    }

    for (name, queued, effect) in [
        (
            "flush-preview-first-head.json",
            false,
            "Shows this chat its project's memories and documents in one rebuild",
        ),
        (
            "flush-preview-first-head-and-drops.json",
            true,
            "Shows this chat its project's memories and documents, and lands queued drops in one rebuild",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, client, settings) = ready();
        project_store(&mut session, dir.path());
        session.features.summarizer = true;
        if !queued {
            session.queued.clear();
        }
        execute(&session, PROJECT_MEMORY);
        let second = PROJECT_MEMORY.replace("(1,", "(2,").replace("'h1'", "'h2'");
        execute(&session, &second);
        let shown = preview(&mut session, &client, &settings, "flush").await;
        assert_eq!(shown.effect.as_deref(), Some(effect));
        assert_eq!(
            serde_json::to_value(&shown.facts.as_ref().unwrap()[0]).unwrap(),
            json!({"label": "Memory changes", "value": 2.0, "unit": "count", "noun": "memories"}),
        );
        samples.insert(name, serde_json::to_value(shown).unwrap());
    }

    // Its preview, made from the saved state of a chat that isn't in memory,
    // could still say `available`.
    let (mut session, client, settings) = wrapup::ready();
    let request = wrapup::request(&session, Some(22));
    let version = session.wrapup_preview(&settings, 22).version;
    let request = wire::ModuleRunRequest::new(request, version, "nothing-yet");
    let answer = session
        .command_run(&client, &settings, &request)
        .await
        .unwrap();
    assert_eq!(answer.outcome, "no_safe_boundary");
    samples.insert(
        "wrapup-run-no-safe-boundary.json",
        serde_json::to_value(answer).unwrap(),
    );

    let update = std::env::var_os("MC_UPDATE_USER_COMMAND_SAMPLES").is_some();
    let dir = std::env::var_os("MC_FLUSH_MEMORY_SAMPLES_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata/mc-user-commands-flush-memory-v1")
        });
    if update {
        std::fs::create_dir_all(&dir).unwrap();
    }
    let mut sums = String::new();
    for (name, body) in samples {
        let bytes = format!("{}\n", serde_json::to_string_pretty(&body).unwrap());
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(bytes.as_bytes())));
        if update {
            std::fs::write(dir.join(name), &bytes).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(dir.join(name)).unwrap(),
            bytes,
            "{name}"
        );
    }
    if update {
        std::fs::write(dir.join("SHA256SUMS"), &sums).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("SHA256SUMS")).unwrap(),
        sums
    );
}
