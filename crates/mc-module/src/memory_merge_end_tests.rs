//! The memory a `ctx_memory` merge leaves ends when the last of its sources
//! would, whether it is a new memory or one of the sources.

use super::*;
use crate::context_db::ContextDb;

const SOONER: i64 = 3_000_000_000_000;
const LATER: i64 = 4_000_000_000_000;

const WHO: Writer<'static> = Writer {
    harness: "opencode",
    session: "s1",
    project: "pj-a",
    authority: None,
    line: None,
};

fn end(conn: &Connection, id: i64) -> Option<i64> {
    conn.query_row(
        "SELECT expires_at FROM memories WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

/// Merge memories that end at `ends`, in that order, with the text of the
/// first one or a new one. The first memory's id, then the survivor's.
fn merge(conn: &mut Connection, ends: &[Option<i64>], new_text: bool) -> (i64, i64) {
    let mut targets = Vec::new();
    for (index, end) in ends.iter().enumerate() {
        let text = format!("Source text {index}.");
        let id = save(conn, &WHO, "NAMING", &text)
            .unwrap()
            .memory_id
            .unwrap();
        conn.execute(
            "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
            params![id, end],
        )
        .unwrap();
        targets.push((id, get_memory(conn, id).unwrap().unwrap().revision));
    }
    let receipt = mutate(
        conn,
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
    .unwrap();
    (targets[0].0, receipt.memory_id.unwrap())
}

#[test]
fn a_merge_ends_when_the_last_of_its_sources_would_have() {
    for (ends, expected) in [
        (vec![Some(SOONER), Some(LATER)], Some(LATER)),
        (vec![Some(LATER), Some(SOONER)], Some(LATER)),
        (vec![Some(SOONER), None], None),
        (vec![None, Some(LATER)], None),
        (
            vec![Some(SOONER), Some(LATER), Some(SOONER + 1)],
            Some(LATER),
        ),
        (vec![Some(SOONER), Some(LATER), None], None),
        (vec![Some(SOONER), None, Some(LATER)], None),
    ] {
        for new_text in [false, true] {
            let mut conn = ContextDb::fresh_in_memory();
            let (first, survivor) = merge(&mut conn, &ends, new_text);
            assert_eq!(survivor != first, new_text);
            assert_eq!(end(&conn, survivor), expected, "{ends:?}, {new_text}");
        }
    }
}

#[test]
fn undoing_a_merge_gives_every_source_its_old_end_back() {
    let mut conn = ContextDb::fresh_in_memory();
    let (survivor, _) = merge(&mut conn, &[Some(SOONER), Some(LATER)], false);
    let source = survivor + 1;
    let owner = person::OwnerRef {
        level: "project".into(),
        owner_id: "pj-a".into(),
    };
    for (id, old) in [(survivor, SOONER), (source, LATER)] {
        let revision = get_memory(&conn, id).unwrap().unwrap().revision;
        let entry = person::entry(&conn, id, revision).unwrap().unwrap();
        assert_eq!(entry.before.as_ref().unwrap()["expiresAt"], json!(old));
        assert_eq!(entry.after["expiresAt"], json!(LATER));
        person::undo(&mut conn, &owner, person::Target { id, revision }, &entry).unwrap();
        let row = get_memory(&conn, id).unwrap().unwrap();
        assert_eq!(
            (
                row.status.as_str(),
                row.superseded_by_memory_id,
                end(&conn, id)
            ),
            ("active", None, Some(old))
        );
    }
}
