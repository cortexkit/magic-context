use super::PROTECTED;
use crate::context_db::ContextDb;
use crate::memory_tool::run;
use crate::memory_writes::person::{self, Edit, LeftAlone};
use crate::memory_writes::restore::tests::{
    keeper_change, keeper_merge, memory, owner, reopen, target, test_store, KEEPER_RUN, WRITER,
};
use crate::memory_writes::{get_memory, PERSON_WRITTEN, PROTECTED as SHARED_PROTECTED};
use rusqlite::{params, Connection};
use serde_json::json;

fn protection(conn: &Connection, id: i64) -> (bool, bool, bool) {
    conn.query_row(
        &format!("SELECT {PROTECTED}, {SHARED_PROTECTED}, {PERSON_WRITTEN} FROM memories m WHERE id = ?1"),
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).unwrap()
}

#[test]
fn real_single_entry_undo_is_not_keeper_protection_but_a_prior_edit_is() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let automated = memory(&mut conn, "Only the keeper changed this text");
    let edited = memory(&mut conn, "A person changed this memory first");
    let edited_target = target(&conn, edited);
    person::edit(
        &mut conn,
        &owner(),
        edited_target,
        &Edit {
            importance: Some(81),
            ..Edit::default()
        },
    )
    .unwrap();
    for id in [automated, edited] {
        keeper_change(&mut conn, &[id], "retire", None, |tx, _| {
            tx.execute(
                "UPDATE memories SET status = 'archived' WHERE id = ?1",
                [id],
            )
            .unwrap();
        });
        let archived = target(&conn, id);
        let entry = person::entry(&conn, id, archived.revision)
            .unwrap()
            .unwrap();
        person::undo(&mut conn, &owner(), archived, &entry).unwrap();
    }
    let check = |conn: &Connection| {
        assert_eq!(
            get_memory(conn, automated).unwrap().unwrap().status,
            "active"
        );
        assert_eq!(protection(conn, automated), (false, true, true));
        assert_eq!(get_memory(conn, edited).unwrap().unwrap().status, "active");
        assert_eq!(protection(conn, edited), (true, true, true));
    };
    check(&conn);
    check(&reopen(conn, &dir));
}

#[test]
fn keeper_run_undo_restores_the_row_and_successor_but_not_keep_or_later_edits() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let source = memory(&mut conn, "Merged source from this run");
    let survivor = memory(&mut conn, "Merged survivor from this run");
    let ends = memory(&mut conn, "Memory with an end condition");
    let kept = memory(&mut conn, "A keep was recorded for this memory");
    let edited = memory(&mut conn, "This memory was edited after the run");
    let original_expiry = 1_900_000_000_000_i64;
    conn.execute(
        "UPDATE memories SET metadata_json = '{\"label\":\"stay\"}', expires_at = ?2 WHERE id = ?1",
        params![ends, original_expiry],
    )
    .unwrap();
    keeper_merge(&mut conn, source, survivor);
    keeper_change(&mut conn, &[ends], "ends_with", None, |tx, _| {
        tx.execute("UPDATE memories SET metadata_json = json_set(metadata_json, '$.until', 'branch is retired'),
                        expires_at = ?2 WHERE id = ?1", params![ends, original_expiry - 86_400_000]).unwrap();
    });
    keeper_change(&mut conn, &[edited], "ends_with", None, |tx, _| {
        tx.execute(
            "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
            params![edited, original_expiry],
        )
        .unwrap();
    });
    conn.execute(
        "UPDATE memories SET verified_at = 1234567 WHERE id = ?1",
        [kept],
    )
    .unwrap();
    run(
        &mut conn,
        &WRITER,
        &json!({"action":"update", "ids":[edited], "content":"Later agent text"}),
    )
    .unwrap();
    let after_agent_edit = get_memory(&conn, edited).unwrap().unwrap();

    let mut conn = reopen(conn, &dir);
    let plan = person::plan_run_undo(&conn, &owner(), KEEPER_RUN).unwrap();
    assert_eq!(plan.left, vec![(edited, LeftAlone::ChangedAfter)]);
    assert_eq!(
        plan.restore
            .iter()
            .map(|(target, _)| target.id)
            .collect::<Vec<_>>(),
        vec![source, survivor, ends]
    );
    person::undo_run(&mut conn, &owner(), KEEPER_RUN, &plan).unwrap();

    let check = |conn: &Connection| {
        let restored = get_memory(conn, source).unwrap().unwrap();
        assert_eq!(
            (restored.status.as_str(), restored.superseded_by_memory_id),
            ("active", None)
        );
        let links: i64 = conn
            .query_row(
                "SELECT count(*) FROM memory_successor_links WHERE source_id = ?1",
                [source],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(links, 0);
        assert_eq!(
            get_memory(conn, survivor).unwrap().unwrap().merged_from,
            None
        );
        let (metadata, expiry): (String, i64) = conn
            .query_row(
                "SELECT metadata_json, expires_at FROM memories WHERE id = ?1",
                [ends],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(metadata, r#"{"label":"stay"}"#);
        assert_eq!(expiry, original_expiry);
        let verified: (i64, i64) = conn
            .query_row(
                "SELECT verified_at, revision FROM memories WHERE id = ?1",
                [kept],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(verified, (1234567, 1));
        assert_eq!(get_memory(conn, edited).unwrap().unwrap(), after_agent_edit);
        for id in [source, survivor, ends] {
            assert_eq!(protection(conn, id), (false, true, true), "memory {id}");
        }
        assert_eq!(protection(conn, kept), (false, false, false));
    };
    check(&conn);
    check(&reopen(conn, &dir));
}

#[test]
fn keeper_and_shared_protection_keep_the_other_nondestructive_guards() {
    let mut conn = ContextDb::fresh_in_memory();
    for (column_change, person_written) in [
        ("safety_critical = 1", false),
        ("status = 'permanent'", false),
        ("authority = 'policy'", false),
        ("source_type = 'person'", true),
    ] {
        let id = memory(&mut conn, column_change);
        conn.execute(
            &format!("UPDATE memories SET {column_change} WHERE id = ?1"),
            [id],
        )
        .unwrap();
        assert_eq!(
            protection(&conn, id),
            (true, true, person_written),
            "{column_change}"
        );
    }
}
