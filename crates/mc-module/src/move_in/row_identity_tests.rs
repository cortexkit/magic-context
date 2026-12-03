use super::*;

fn stop_at(fixture: &Fixture, req: &MoveRequest, phase: &'static str) {
    CRASH_PHASE.with_borrow_mut(|current| *current = Some(phase));
    assert!(fixture.run(req).unwrap_err().starts_with(MOVE_INCOMPLETE));
}

#[test]
fn review4_same_owner_rowid_reuse_relabels_search_text() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let conn = fixture.context();
    for rowid in 1..=8 {
        conn.execute("INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES (?1,'another-chat',?2,?1,'user','unrelated')", params![rowid, format!("z-{rowid}")]).unwrap();
    }
    conn.execute_batch(
        "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES
            (9,'oc-synthetic','oc-3',3,'user','cobalt third'),(12,'oc-synthetic','oc-6',6,'user','newest reply');
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES ('oc-synthetic',3,9,3),('oc-synthetic',6,12,6);
         INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at) VALUES
            ('oc-synthetic','opencode2','oc-3',3,'v3','h3','user',1),('oc-synthetic','opencode2','oc-6',6,'v6','h6','user',1);
         INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES ('oc-synthetic','opencode2',6,1);",
    ).unwrap();
    let req = request(FORWARD);
    stop_at(&fixture, &req, "stage/ready");
    // Rewind from ordinal 3; it is now empty, so the subsequent messages
    // get the earlier rowids when the old worker indexes them again.
    conn.execute_batch(
        "DELETE FROM message_history_fts WHERE rowid IN (SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id='oc-synthetic' AND message_ordinal>=3);
         DELETE FROM message_fts_rowid_map WHERE session_id='oc-synthetic' AND message_ordinal>=3;
         DELETE FROM message_history_source WHERE session_id='oc-synthetic' AND harness='opencode2' AND message_ordinal>=3;
         INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES ('oc-synthetic','oc-4',4,'user','portable sapphire');
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES ('oc-synthetic',4,last_insert_rowid(),4);
         INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES ('oc-synthetic','oc-5',5,'user','merged message');
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES ('oc-synthetic',5,last_insert_rowid(),5);
         INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES ('oc-synthetic','oc-6',6,'user','newest reply');
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES ('oc-synthetic',6,last_insert_rowid(),6);",
    ).unwrap();
    let reused = || {
        rows(&conn, "SELECT rowid,session_id,message_id,message_ordinal,content FROM message_history_fts WHERE rowid BETWEEN 9 AND 11 ORDER BY rowid", &[])
    };
    let before = reused();
    assert_eq!(before.len(), 3);
    stop_at(&fixture, &req, "renumber/message_history_fts");
    assert_eq!(
        reused(),
        before,
        "a planned FTS update or delete hit another message"
    );

    let reply = fixture.run(&req).unwrap();
    // The final old-session cleanup may now remove the replacements. None
    // may appear under a destination message that did not supply its text.
    assert!(rows(
        &conn,
        "SELECT rowid FROM message_history_fts WHERE session_id='cc-synthetic'",
        &[]
    )
    .is_empty());
    assert!(
        reply.source_advanced,
        "a skipped planned search write was not reported"
    );
    assert_eq!(
        serde_json::to_vec(&fixture.run(&req).unwrap()).unwrap(),
        serde_json::to_vec(&reply).unwrap()
    );
}

#[test]
fn same_owner_reused_compression_depth_is_not_deleted() {
    let fixture = Fixture::new();
    let req = request(FORWARD);
    let conn = fixture.context();
    conn.execute("INSERT INTO compression_depth(session_id,harness,message_ordinal,depth) VALUES (?1,'opencode2',4,1)", [SOURCE]).unwrap();
    let old = conn.last_insert_rowid();
    stop_at(&fixture, &req, "stage/ready");
    conn.execute("DELETE FROM compression_depth WHERE rowid=?1", [old])
        .unwrap();
    conn.execute("INSERT INTO compression_depth(session_id,harness,message_ordinal,depth) VALUES (?1,'opencode2',6,2)", [SOURCE]).unwrap();
    assert_eq!(conn.last_insert_rowid(), old);
    fixture.run(&req).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT rowid,message_ordinal,depth FROM compression_depth WHERE session_id=?1",
            [SOURCE],
            |row| Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?
            ))
        )
        .unwrap(),
        (old, 6, 2)
    );
}

#[test]
fn same_owner_reused_search_source_does_not_move_under_a_different_message() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let conn = fixture.context();
    let req = request(FORWARD);
    stop_at(&fixture, &req, "stage/ready");
    // Keep the search text untouched so only the metadata predicate can
    // stop another message's source version from following the text.
    conn.execute_batch("UPDATE message_history_source SET message_id='oc-3',message_ordinal=3,source_version='reused' WHERE message_id='oc-4';
        UPDATE message_history_source SET message_id='oc-6',message_ordinal=6,source_version='reused' WHERE message_id='oc-5';").unwrap();
    let reused = || {
        rows(&conn, "SELECT rowid,session_id,message_id,message_ordinal,source_version FROM message_history_source WHERE source_version='reused' ORDER BY rowid", &[])
    };
    let before = reused();
    stop_at(&fixture, &req, "renumber/message_history_source");
    assert_eq!(
        reused(),
        before,
        "planned source metadata update or delete hit another message"
    );
    assert!(fixture.run(&req).unwrap().source_advanced);
}

#[test]
fn a_replaced_skip_marker_is_not_carried_as_the_planned_marker() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let req = request(FORWARD);
    let conn = fixture.context();
    stop_at(&fixture, &req, "stage/ready");
    conn.execute("UPDATE schema_migrations_meta SET value='{}' WHERE key='message_index_skip:[\"oc-synthetic\",\"oc-6\"]'", []).unwrap();
    assert!(fixture.run(&req).unwrap().source_advanced);
    assert!(rows(
        &conn,
        "SELECT key FROM schema_migrations_meta WHERE key LIKE 'message_index_skip:%'",
        &[]
    )
    .is_empty());
}
