//! A `ctx_memory` merge keeps a safety rule protected: the memory it leaves
//! inherits the safety assessment of its sources, as the one a summarizer's
//! merge leaves does.

use super::*;
use crate::context_db::ContextDb;

const WHO: Writer<'static> = Writer {
    harness: "opencode",
    session: "s1",
    project: "pj-a",
    authority: None,
    line: None,
};

/// Merge memories with these safety flags and importances, in that order,
/// into the text of the first one or a new one. Whether a new memory was
/// made, and the flag and importance of the one that is left.
fn merged(rows: &[(Option<i64>, i64)], new_text: bool) -> (bool, Option<i64>, i64) {
    let mut conn = ContextDb::fresh_in_memory();
    let mut targets = Vec::new();
    for (index, (flag, importance)) in rows.iter().enumerate() {
        let id = save(
            &mut conn,
            &WHO,
            "CONSTRAINTS",
            &format!("Source text {index}."),
        )
        .unwrap()
        .memory_id
        .unwrap();
        conn.execute(
            "UPDATE memories SET safety_critical = ?2, importance = ?3 WHERE id = ?1",
            params![id, flag, importance],
        )
        .unwrap();
        targets.push((id, get_memory(&conn, id).unwrap().unwrap().revision));
    }
    let survivor = mutate(
        &mut conn,
        &WHO,
        &Change {
            operation: Operation::Merge,
            targets: &targets,
            content: Some(if new_text {
                "One new text."
            } else {
                "Source text 0."
            }),
            category: None,
            reason: None,
        },
    )
    .unwrap()
    .memory_id
    .unwrap();
    conn.query_row(
        "SELECT safety_critical, importance FROM memories WHERE id = ?1 AND status = 'active'",
        [survivor],
        |row| Ok((survivor != targets[0].0, row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

#[test]
fn a_merge_with_a_safety_rule_leaves_a_safety_rule() {
    // The rule is not the memory that stays, which has a low importance.
    for new_text in [false, true] {
        assert_eq!(
            merged(&[(None, 40), (Some(1), 95)], new_text),
            (new_text, Some(1), 80),
            "{new_text}"
        );
    }
    // The rule itself stays, with the importance it had.
    assert_eq!(
        merged(&[(Some(1), 95), (Some(0), 40)], false),
        (false, Some(1), 95)
    );
}

#[test]
fn a_merge_without_a_safety_rule_makes_none() {
    // Every source was assessed as not critical, so what is left isn't.
    assert_eq!(
        merged(&[(Some(0), 40), (Some(0), 90)], false),
        (false, Some(0), 40)
    );
    // One was never assessed, so what is left is assessed again.
    assert_eq!(
        merged(&[(Some(0), 40), (None, 90)], false),
        (false, None, 40)
    );
    assert_eq!(merged(&[(Some(0), 40), (None, 90)], true), (true, None, 50));
}
