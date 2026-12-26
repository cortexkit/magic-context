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
            undo(&owner, whole_run, run, id).await;
            assert_eq!(scores(&conn, id), before, "{set}, whole run: {whole_run}");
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
    let (_, edited) = owner
        .apply("project_memory_edit", project(), args, "edit")
        .await;
    assert_eq!(edited["outcome"], "applied");
    let (_, undone) = owner
        .apply(
            "project_memory_undo",
            project(),
            json!({"id": id, "revision": 2}),
            "undo",
        )
        .await;
    assert_eq!(undone["outcome"], "applied");
    for (id, category, revision) in [(id, "swe:architecture", 3), (other, "swe:constraints", 1)] {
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
