use super::*;
use crate::move_in::tests::{summary_word_hits, summary_word_integrity};

#[test]
fn replacement_exchanges_and_removes_summary_words_with_triggers_disabled() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let replacement = Replacement::new(&conn, "active".into(), "active".into()).unwrap();
    let mut unit = Unit {
        key: units::Key::new("chat", "opencode2", "source"),
        state: "copying".into(),
        reason: None,
        mark: String::new(),
        info: units::Info {
            replacement: Some(replacement.clone()),
            ..Default::default()
        },
        targets: Default::default(),
        target: Some(replacement.target.clone()),
        receipt: None,
    };
    conn.execute_batch(
        "INSERT INTO app_moves(move_id,state,step,apps,after_switch,old_store,created_at_ms,updated_at_ms)
         VALUES ('replace','running','chats','[]',0,'unused',0,0);",
    )
    .unwrap();
    for (chat, word) in [
        (&replacement.previous, "copperbark"),
        (&replacement.staging, "silverleaf"),
    ] {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
             VALUES (?1,'opencode2',1,0,0,'Summary',?2,0)",
            params![chat, word],
        ).unwrap();
    }

    let expect = |conn: &Connection, first: &str, second: &str| {
        assert_eq!(summary_word_hits(conn, "opencode2", first, "copperbark"), 1);
        assert_eq!(summary_word_hits(conn, "opencode2", first, "silverleaf"), 0);
        assert_eq!(
            summary_word_hits(conn, "opencode2", second, "silverleaf"),
            1
        );
        assert_eq!(
            summary_word_hits(conn, "opencode2", second, "copperbark"),
            0
        );
        summary_word_integrity(conn);
    };
    expect(&conn, &replacement.previous, &replacement.staging);
    replacement
        .forward(&mut conn, "replace", &mut unit)
        .unwrap();
    expect(&conn, &replacement.backup, &replacement.target);
    replacement.back(&mut conn, "replace", &mut unit).unwrap();
    expect(&conn, &replacement.previous, &replacement.staging);

    let pages = |conn: &Connection| {
        conn.query_row(
            "SELECT count(*) FROM compartments_fts_data WHERE instr(block, CAST('silverleaf' AS BLOB)) > 0",
            [],
            |r| r.get::<_, i64>(0),
        ).unwrap()
    };
    assert!(pages(&conn) > 0);
    conn.execute(
        "DELETE FROM compartments WHERE session_id=?1",
        [&replacement.staging],
    )
    .unwrap();
    assert_eq!(
        summary_word_hits(&conn, "opencode2", &replacement.staging, "silverleaf"),
        0
    );
    assert_eq!(
        summary_word_hits(&conn, "opencode2", &replacement.previous, "copperbark"),
        1
    );
    assert_eq!(pages(&conn), 0);
    summary_word_integrity(&conn);
}
