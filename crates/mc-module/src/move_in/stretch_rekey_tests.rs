use super::*;

#[test]
fn closing_r28_same_owner_stretch_recut_reuses_the_planned_rowid() {
    let fixture = Fixture::new();
    fixture.stretch(1, 1, 1, 2, true);
    fixture.stretch(2, 2, 3, 6, true);
    let conn = fixture.context();
    let planned: i64 = conn
        .query_row(
            "SELECT rowid FROM history_stretches WHERE session_id=?1 AND stretch_index=2",
            [SOURCE],
            |row| row.get(0),
        )
        .unwrap();
    let req = request(FORWARD);
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    conn.execute(
        "DELETE FROM history_stretches WHERE session_id=?1 AND stretch_index>=2",
        [SOURCE],
    )
    .unwrap();
    conn.execute("INSERT INTO history_stretches(session_id,harness,stretch_index,first_sequence,last_sequence,first_message,last_message,members,input_tokens,input_fingerprint,created_at,p1,p4,written_at)
        VALUES (?1,'opencode2',2,2,2,3,6,1,100,'late-recut',2,'Late paid stretch','Late short stretch',2)", [SOURCE]).unwrap();
    assert_eq!(
        conn.last_insert_rowid(),
        planned,
        "the re-cut did not reuse the planned rowid"
    );
    let replacement = || {
        rows(
            &conn,
            "SELECT rowid,* FROM history_stretches WHERE input_fingerprint='late-recut'",
            &[],
        )
    };
    let before = replacement();
    let reply = fixture.run(&req).unwrap();
    assert_eq!(
        replacement(),
        before,
        "a late re-cut that reused the planned rowid moved in source numbering"
    );
    assert_eq!(reply.late_source_rows.get("history_stretches"), Some(&1));
    assert_eq!(
        rows(
            &conn,
            "SELECT stretch_index FROM history_stretches WHERE session_id=?1",
            &[&req.session.session]
        )
        .len(),
        1
    );
}

#[test]
fn the_fresh_context_schema_has_no_legacy_user_memory_candidates_table() {
    let fixture = Fixture::new();
    assert!(rows(
        &fixture.context(),
        "SELECT name FROM sqlite_schema WHERE name='user_memory_candidates'",
        &[]
    )
    .is_empty());
}
