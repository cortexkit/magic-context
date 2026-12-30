//! What the person's undo and restore commands put back: every value the
//! undone change wrote, and exactly the memories the preview named.

use super::*;

/// A memory's safety flag, importance and classification time.
type Scores = (Option<i64>, Option<i64>, Option<i64>);

fn scores(conn: &Connection, id: i64) -> Scores {
    conn.query_row(
        "SELECT safety_critical, importance, classified_at FROM memories WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn scored(conn: &Connection, content: &str, (flag, importance, classified): Scores) -> i64 {
    let id = memory(conn, "project", PROJECT, ARCHITECTURE, content);
    conn.execute(
        "UPDATE memories SET safety_critical = ?2, importance = ?3, classified_at = ?4 WHERE id = ?1",
        params![id, flag, importance, classified],
    )
    .unwrap();
    id
}

/// Undo what `run` did to memory `id` at revision 2: the whole run, or that
/// one change.
async fn undo(owner: &Owner, whole_run: bool, run: i64, id: i64) -> Value {
    let (command, args) = if whole_run {
        ("dreamer_undo_run", json!({"run_id": run}))
    } else {
        ("project_memory_undo", json!({"id": id, "revision": 2}))
    };
    let (preview, answer) = owner.apply(command, project(), args, "undo").await;
    assert_eq!(answer["outcome"], "applied", "{answer}");
    preview
}

#[tokio::test]
async fn undoing_a_classification_puts_the_safety_flag_back_with_the_scores() {
    let never: Scores = (None, Some(40), None);
    let rule: Scores = (Some(1), Some(90), Some(5));
    for whole_run in [true, false] {
        for (before, set, after) in [
            // It made an ordinary memory a safety rule.
            (
                never,
                "safety_critical = 1, importance = 80, classified_at = 20",
                (Some(1), Some(80), Some(20)),
            ),
            // It took the flag from a safety rule.
            (
                rule,
                "safety_critical = 0, importance = 30, classified_at = 20",
                (Some(0), Some(30), Some(20)),
            ),
        ] {
            let owner = Owner::new();
            let mut conn = owner.conn();
            let id = scored(&conn, "Never push without asking.", before);
            let run = dream_run_setting(&mut conn, &[id], set);
            assert_eq!(scores(&conn, id), after);
            assert_eq!(row(&conn, id).unwrap().4, 2);
            undo(&owner, whole_run, run, id).await;
            assert_eq!(scores(&conn, id), before, "{set}, whole run: {whole_run}");
            assert_eq!(row(&conn, id).unwrap().4, 65_539);
        }
    }
}

#[tokio::test]
async fn an_older_history_entry_leaves_the_safety_flag_and_keeps_its_floor() {
    for whole_run in [true, false] {
        for (flag, expected) in [(1, 80), (0, 40)] {
            let owner = Owner::new();
            let mut conn = owner.conn();
            let id = scored(&conn, "Never push without asking.", (None, Some(40), None));
            let run = dream_run_setting(
                &mut conn,
                &[id],
                &format!("safety_critical = {flag}, importance = 85, classified_at = 20"),
            );
            // History written before it recorded the classification.
            conn.execute_batch(
                "UPDATE memory_history SET
                     before_json = json_remove(before_json, '$.snapshot.safetyCritical', '$.snapshot.classifiedAt'),
                     after_json = json_remove(after_json, '$.snapshot.safetyCritical', '$.snapshot.classifiedAt');
                 UPDATE memory_journal SET
                     before_json = json_remove(before_json, '$.rows[0].before.safetyCritical', '$.rows[0].before.classifiedAt',
                                               '$.rows[0].after.safetyCritical', '$.rows[0].after.classifiedAt');",
            )
            .unwrap();
            let preview = undo(&owner, whole_run, run, id).await;
            assert_eq!(
                scores(&conn, id),
                (Some(flag), Some(expected), Some(20)),
                "whole run: {whole_run}"
            );
            if !whole_run {
                let importance = &preview["table"]["rows"][1];
                assert_eq!(importance["label"], "Importance");
                assert_eq!(importance["cells"][1]["value"], expected as f64);
            }
        }
    }
}

/// Undoing an edit of both text and category passes through no state in
/// which the memory repeats another one.
#[tokio::test]
async fn an_edit_of_text_and_category_is_undone_beside_a_memory_with_the_old_text() {
    let owner = Owner::new();
    let conn = owner.conn();
    let text = "Views are immutable.";
    let id = memory(&conn, "project", PROJECT, ARCHITECTURE, text);
    let other = memory(
        &conn,
        "project",
        PROJECT,
        ("swe:constraints", "CONSTRAINTS"),
        text,
    );
    let args = json!({"id": id, "content": "Views never change.", "category": "swe:constraints"});
    let (preview, edited) = owner
        .apply("project_memory_edit", project(), args, "edit")
        .await;
    assert_eq!(edited["outcome"], "applied");
    let shown = &preview["table"]["rows"][2];
    assert_eq!(shown["label"], "Revision");
    assert_eq!(shown["cells"][1]["value"], 2.0);
    assert_eq!(row(&conn, id).unwrap().4, 65_538);
    let (preview, undone) = owner
        .apply(
            "project_memory_undo",
            project(),
            json!({"id": id, "revision": 65_538}),
            "undo",
        )
        .await;
    assert_eq!(undone["outcome"], "applied");
    assert!(preview["effect"]
        .as_str()
        .unwrap()
        .contains("before revision 2."));
    assert_eq!(preview["table"]["rows"][2]["cells"][1]["value"], 3.0);
    for (id, category, revision) in [
        (id, "swe:architecture", 131_075),
        (other, "swe:constraints", 1),
    ] {
        assert_eq!(
            row(&conn, id).unwrap(),
            (
                text.into(),
                category.into(),
                Some(50),
                "active".into(),
                revision
            )
        );
    }
}

fn archived(conn: &Connection, content: &str) -> i64 {
    let id = memory(conn, "project", PROJECT, ARCHITECTURE, content);
    conn.execute(
        "UPDATE memories SET status = 'archived' WHERE id = ?1",
        [id],
    )
    .unwrap();
    id
}

#[tokio::test]
async fn an_undo_that_keeps_the_current_text_reports_the_existing_revision() {
    let owner = Owner::new();
    let mut conn = owner.conn();
    let id = memory(&conn, "project", PROJECT, ARCHITECTURE, "Original text.");
    agent_update(&mut conn, id, "Edited text.");
    agent_update(&mut conn, id, "Original text.");
    assert_eq!(row(&conn, id).unwrap().4, 3);
    crate::replica::test_support::mark_sent(&conn);

    let (preview, answer) = owner
        .apply(
            "project_memory_undo",
            project(),
            json!({"id": id, "revision": 2}),
            "undo-no-change",
        )
        .await;
    assert_eq!(preview["table"]["rows"][2]["cells"][1]["value"], 3.0);
    assert_eq!(answer["outcome"], "applied");
    assert_eq!(answer["facts"][0]["value"], 0.0);
    assert_eq!(answer["facts"][1]["value"], 3.0);
    assert_eq!(row(&conn, id).unwrap().4, 3);
    assert_eq!(
        owner.memory_get(id).await["history"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM replica_outbox WHERE local_id = ?1",
            id
        ),
        0
    );
}

fn status(conn: &Connection, id: i64) -> String {
    row(conn, id).unwrap().3
}

/// The preview skipped a memory because a live one had its text. Once that
/// one is gone, the restore would bring the skipped one back too, so it asks
/// for a new preview first.
#[tokio::test]
async fn a_restore_whose_skipped_memory_could_return_needs_a_new_preview() {
    let owner = Owner::new();
    let conn = owner.conn();
    let skipped = archived(&conn, "Views are immutable.");
    let offered = archived(&conn, "Views are numbered.");
    let live = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Views are immutable.",
    );
    let args = json!({"ids": format!("{skipped},{offered}")});
    let preview = owner
        .preview("project_memory_restore", project(), args.clone())
        .await
        .unwrap();
    assert_eq!(preview["facts"][0]["value"], 1.0);
    assert_eq!(preview["facts"][2]["label"], "Would repeat a live memory");
    conn.execute(
        "UPDATE memories SET status = 'archived' WHERE id = ?1",
        [live],
    )
    .unwrap();
    let answer = owner
        .run(
            "project_memory_restore",
            project(),
            args.clone(),
            preview["version"].as_str().unwrap(),
            "stale",
        )
        .await
        .unwrap();
    assert_eq!(answer["outcome"], "preview_stale");
    for id in [skipped, offered] {
        assert_eq!(status(&conn, id), "archived");
    }
    let (preview, _) = owner
        .apply("project_memory_restore", project(), args, "again")
        .await;
    assert_eq!(preview["facts"][0]["value"], 2.0);
    for id in [skipped, offered] {
        assert_eq!(status(&conn, id), "active");
    }
}

/// Of two archived memories with one text only the first can come back. The
/// preview says so and the restore does it. In another category the same text
/// is another memory.
#[tokio::test]
async fn a_restore_of_two_memories_with_one_text_brings_back_the_first() {
    let owner = Owner::new();
    let conn = owner.conn();
    let first = archived(&conn, "Views are immutable.");
    let repeat = archived(&conn, "views  are immutable.");
    let elsewhere = archived(&conn, "Views are immutable.");
    conn.execute(
        "UPDATE memories SET category = 'swe:constraints', origin_category = 'CONSTRAINTS' WHERE id = ?1",
        [elsewhere],
    )
    .unwrap();
    let (preview, answer) = owner
        .apply(
            "project_memory_restore",
            project(),
            json!({"ids": format!("{first},{repeat},{elsewhere}")}),
            "restore",
        )
        .await;
    assert_eq!(preview["facts"][0]["value"], 2.0);
    assert_eq!(preview["facts"][2]["label"], "Would repeat a live memory");
    assert_eq!(preview["facts"][2]["value"], 1.0);
    assert_eq!(answer["outcome"], "applied");
    assert_eq!(answer["facts"][0]["value"], 2.0);
    assert_eq!(
        [first, repeat, elsewhere].map(|id| status(&conn, id)),
        ["active", "archived", "active"]
    );
}
