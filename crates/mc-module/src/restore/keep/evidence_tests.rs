use super::*;

fn fact(conn: &Connection, session: &str, key: &str, id: i64) {
    summary(conn, session, 1);
    conn.execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at)
         VALUES (?1,'pj-restore',?1,?2,20)", params![session, id],
    ).unwrap();
    conn.execute(
        "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,child_session_id,carrier,state,request_json,started_at)
         VALUES (?1,'pj-restore',?1,1,'turn_one',?1,'pi','child','runner','published','{}',1)", [session],
    ).unwrap();
    conn.execute(
        "INSERT INTO memory_pending_facts(id,project_path,publication_id,fact_index,category,content,anchor_known,state,fact_attempts)
         VALUES (?1,'pj-restore',?2,0,'Decisions',?2,1,'applied',1)", params![id, session],
    ).unwrap();
    conn.execute(
        "INSERT INTO memory_decision_receipts(decision_key,project_path,fact_id,receipt_json,resolved_at)
         VALUES (?1,'pj-restore',?2,'{}',10)", params![key, id],
    ).unwrap();
}

const QUOTE: &str = r#"[{"text":"verbatim words","window":"surrounding words","ordinal":1}]"#;

#[test]
fn carried_quotes_require_a_chat_link_that_survives_restore() {
    let f = Fixture::new();
    let old = db(&f.undo);
    let backup = db(&f.backup);
    fact(&old, "local chat", "local quote", 5);
    fact(&backup, "different chat", "local quote", 5);
    fact(&old, "backup chat", "linked quote", 6);
    fact(&backup, "backup chat", "linked quote", 12);
    for (id, text, key) in [
        (1, "Local rule", "local quote"),
        (2, "Linked rule", "linked quote"),
    ] {
        memory(&old, id, ("project", PROJECT), text, 2);
        old.execute(
            "INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key)
             VALUES (?1,0,'',10,'write',?2,'[]',?3)", params![id, QUOTE, key],
        ).unwrap();
    }
    drop((old, backup));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let quote = |rule| db.query_row(
            "SELECT h.evidence_json FROM memory_history h JOIN memories m ON m.id=h.memory_id WHERE m.content=?1",
            [rule], |row| row.get::<_, String>(0),
        ).unwrap();
        assert_eq!(quote("Local rule"), "[]");
        assert_eq!(quote("Linked rule"), QUOTE);
        for session in ["local chat", "backup chat"] {
            let count = || db.query_row("SELECT count(*) FROM compartments WHERE session_id=?1", [session], |r| r.get::<_, usize>(0)).unwrap();
            assert_eq!(count(), 1);
            crate::retire::delete::erase_chat(db, session, HARNESS.into(), None).unwrap();
            assert_eq!(count(), 0);
        }
        let after = quote("Linked rule");
        assert!(!after.contains("verbatim words"));
        assert!(!after.contains("surrounding words"));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&after).unwrap(), json!([{"ordinal":1}]));
    });
}
