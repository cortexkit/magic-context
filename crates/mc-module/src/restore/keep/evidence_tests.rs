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
        old.execute(
            "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,before_json,after_json)
             VALUES ('pj-restore',?1,'write','{}',10,?2,?2)", params![key, json!({
                "writer":"ctx_memory", "operation":"write", "evidence":serde_json::from_str::<serde_json::Value>(QUOTE).unwrap()
             }).to_string()],
        ).unwrap();
    }
    backup.execute(
        "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at)
         VALUES ('pj-restore','linked quote','write','{}',10)", [],
    ).unwrap();
    drop((old, backup));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let quote = |db: &Connection, rule| db.query_row(
            "SELECT h.evidence_json FROM memory_history h JOIN memories m ON m.id=h.memory_id WHERE m.content=?1",
            [rule], |row| row.get::<_, String>(0),
        ).unwrap();
        assert_eq!(quote(db, "Local rule"), "[]");
        assert_eq!(quote(db, "Linked rule"), QUOTE);
        let journal_quote = |db: &Connection, rule| db.query_row(
            "SELECT json_extract(j.after_json,'$.evidence') FROM memory_history h
             JOIN memories m ON m.id=h.memory_id JOIN memory_journal j USING(decision_key) WHERE m.content=?1",
            [rule], |row| row.get::<_, String>(0),
        ).unwrap();
        assert_eq!(journal_quote(db, "Local rule"), "[]");
        assert!(journal_quote(db, "Linked rule").contains("verbatim words"));
        let linked_id = db.query_row("SELECT id FROM memories WHERE content='Linked rule'", [], |row| row.get::<_, i64>(0)).unwrap();
        db.execute("UPDATE memories SET status='archived' WHERE id=?1", [linked_id]).unwrap();
        let reader = mc_db::memory_profile::visibility::Reader::for_session(None);
        let error = crate::memory_writes::restore::restore(
            crate::memory_writes::immediate(db).unwrap(), PROJECT, linked_id, None, &reader,
        ).unwrap_err();
        assert!(error.contains("no record of who archived it"), "{error}");
        for session in ["local chat", "backup chat"] {
            let count = |db: &Connection| db.query_row("SELECT count(*) FROM compartments WHERE session_id=?1", [session], |r| r.get::<_, i64>(0)).unwrap();
            assert_eq!(count(db), 1);
            crate::retire::delete::erase_chat(db, session, HARNESS.into(), None).unwrap();
            assert_eq!(count(db), 0);
        }
        let after = quote(db, "Linked rule");
        assert!(!after.contains("verbatim words"));
        assert!(!after.contains("surrounding words"));
        let journal = journal_quote(db, "Linked rule");
        assert!(!journal.contains("verbatim words"));
        assert!(!journal.contains("surrounding words"));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&after).unwrap(), json!([{"ordinal":1}]));
    });
}

#[test]
fn a_prior_restore_alias_and_nested_evidence_still_lead_to_the_original_chat() {
    let f = Fixture::new();
    let old = db(&f.undo);
    fact(&old, "backup chat", "linked quote", 6);
    fact(&db(&f.backup), "backup chat", "linked quote", 12);
    let nested = json!({
        "restoredDecisionKey":"earlier undo",
        "originalEvidence": {
            "restoredDecisionKey":"linked quote",
            "originalEvidence": serde_json::from_str::<serde_json::Value>(QUOTE).unwrap()
        }
    })
    .to_string();
    for (id, key, quote) in [
        (1, "prior carried key", QUOTE),
        (2, "nested undo", nested.as_str()),
    ] {
        memory(&old, id, ("project", PROJECT), key, 2);
        old.execute(
            "INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key)
             VALUES (?1,0,'',10,'write',?2,'[]',?3)", params![id, quote, key],
        ).unwrap();
    }
    old.execute(
        "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at)
         VALUES ('pj-restore','prior carried key','write','{\"restoredDecisionKey\":\"linked quote\"}',10)", [],
    ).unwrap();
    drop(old);

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let quotes = |db: &Connection| {
            db.prepare("SELECT evidence_json FROM memory_history ORDER BY memory_id")
                .unwrap()
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(quotes(db), [QUOTE, nested.as_str()]);
        crate::retire::delete::erase_chat(db, "backup chat", HARNESS.into(), None).unwrap();
        for quote in quotes(db) {
            assert!(quote.contains("ordinal"));
            assert!(!quote.contains("verbatim words"));
            assert!(!quote.contains("surrounding words"));
        }
    });
}
