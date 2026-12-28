use super::super::head_bytes_tests::execute;
use super::*;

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
            "Queued drops",
            "Drops remove",
            "Memory changes",
            "Cleanup removes",
            "Rewrites once",
        ]
    );
    assert_eq!(
        serde_json::to_value(&shown.facts.as_ref().unwrap()[2]).unwrap(),
        json!({"label": "Memory changes", "value": 1.0, "unit": "count"}),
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
            Some("Shows the changed memories and lands queued drops and cleanup in one rebuild")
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
