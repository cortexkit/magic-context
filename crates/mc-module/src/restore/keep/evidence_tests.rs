use super::*;
use serde_json::Value;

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

fn linked_quote(key: &str, text: &str) -> Value {
    json!({
        "restoredDecisionKey": key,
        "originalEvidence": [{"text": text, "window": "private context", "ordinal": 1}],
    })
}

fn history(conn: &Connection, id: i64, key: &str, evidence: &Value) {
    conn.execute(
        "INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key)
         SELECT ?1,coalesce(max(revision)+1,0),'',10,'write',?2,'[]',?3
           FROM memory_history WHERE memory_id=?1", params![id, evidence.to_string(), key],
    ).unwrap();
}

fn journal(conn: &Connection, key: &str, receipt: Value, before: Value, after: Value) {
    conn.execute(
        "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,before_json,after_json)
         VALUES ('pj-restore',?1,'write',?2,10,?3,?4)",
        params![key, receipt.to_string(), before.to_string(), after.to_string()],
    ).unwrap();
}

fn json_column(db: &Connection, sql: &str) -> Value {
    let text: String = db.query_row(sql, [], |row| row.get(0)).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn backup_preserves_two_chat_links(f: &Fixture) {
    for (db, offset) in [(db(&f.undo), 0), (db(&f.backup), 10)] {
        fact(&db, "first chat", "first decision", 5 + offset);
        fact(&db, "second chat", "second decision", 6 + offset);
    }
}

#[test]
fn rekeyed_history_keeps_only_quotes_its_journal_can_link() {
    let f = Fixture::new();
    backup_preserves_two_chat_links(&f);
    let old = db(&f.undo);
    let first = linked_quote("first decision", "first quote");
    let second = linked_quote("second decision", "second quote");
    for (id, name, evidence) in [(1, "First rule", &first), (2, "Second rule", &second)] {
        memory(&old, id, ("project", PROJECT), name, 2);
        history(&old, id, "batch decision", evidence);
        history(&old, id, "history without a journal", evidence);
    }
    history(&old, 1, "backup journal only", &first);
    journal(
        &db(&f.backup),
        "backup journal only",
        json!({}),
        json!({}),
        json!({}),
    );
    journal(&old, "batch decision", json!({}), json!({}), json!({}));
    drop(old);

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let all = json_column(db,
            "SELECT json_group_array(json(evidence_json)) FROM
               (SELECT evidence_json FROM memory_history h JOIN memory_journal j USING(decision_key) ORDER BY h.memory_id)");
        assert_eq!(all, json!([first, []]));
        let unchanged = json_column(db,
            "SELECT json_group_array(json(evidence_json)) FROM
               (SELECT evidence_json FROM memory_history WHERE decision_key='history without a journal' ORDER BY memory_id)");
        assert_eq!(unchanged, json!([first, second]));
        let unlinked = json_column(db,
            "SELECT json_group_array(json(evidence_json)) FROM memory_history h
             WHERE NOT EXISTS (SELECT 1 FROM memory_journal j WHERE j.decision_key=h.decision_key)
               AND h.decision_key<>'history without a journal'");
        assert_eq!(unlinked, json!([[]]));
    });
}

#[test]
fn carried_receipts_do_not_keep_an_earlier_quote_or_unverified_link() {
    let f = Fixture::new();
    let old = db(&f.undo);
    memory(&old, 1, ("project", PROJECT), "Rule without a chat", 2);
    history(&old, 1, "receipt decision", &json!([]));
    let quote = json!([{"text":"receipt quote","window":"receipt context"}]);
    journal(
        &old,
        "receipt decision",
        json!({
            "state": "applied", "evidence": quote, "originalEvidence": quote,
            "restoredDecisionKey": "chat not present",
        }),
        json!({}),
        json!({}),
    );
    drop(old);

    let (context, _) = f.finish();
    context.with_connection(|db| {
        assert_eq!(
            json_column(db, "SELECT receipt_json FROM memory_journal"),
            json!({"state":"applied"})
        );
    });
}

#[test]
fn a_backup_receipt_must_name_the_same_publication_fact_and_chat() {
    let f = Fixture::new();
    let old = db(&f.undo);
    let backup = db(&f.backup);
    for (id, name, key) in [
        (1, "different publication", "publication decision"),
        (2, "different index", "index decision"),
        (3, "different chat", "chat decision"),
    ] {
        fact(&old, name, key, id);
        fact(&backup, name, key, id + 10);
        memory(&old, id, ("project", PROJECT), name, 2);
        history(&old, id, key, &linked_quote(key, name));
    }
    backup.execute_batch(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at)
         VALUES ('replacement publication','pj-restore','different publication',20,20);
         UPDATE memory_pending_facts SET publication_id='replacement publication' WHERE id=11;
         UPDATE memory_pending_facts SET fact_index=1 WHERE id=12;
         UPDATE memory_publications SET source_session_id='unrelated chat' WHERE publication_id='different chat';",
    ).unwrap();
    drop((old, backup));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        assert_eq!(json_column(db,
            "SELECT json_group_object(m.content,json(h.evidence_json)) FROM memory_history h JOIN memories m ON m.id=h.memory_id"),
            json!({"different publication":[],"different index":[],"different chat":[]}));
    });
}

#[test]
fn malformed_history_evidence_is_dropped_even_with_a_verified_chat_link() {
    let f = Fixture::new();
    backup_preserves_two_chat_links(&f);
    let old = db(&f.undo);
    memory(&old, 1, ("project", PROJECT), "Rule from the first chat", 2);
    history(&old, 1, "first decision", &json!([]));
    old.execute(
        "UPDATE memory_history SET evidence_json=?1, previous_text='Earlier rule text' WHERE memory_id=1",
        [r#"[{"text":"unparseable private quote","window":"surrounding words"}"#],
    ).unwrap();
    drop(old);

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let row: (String, String, String, String) = db
            .query_row(
                "SELECT m.content,h.previous_text,h.decision_key,h.evidence_json
             FROM memory_history h JOIN memories m ON m.id=h.memory_id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(row.0, "Rule from the first chat");
        assert_eq!(row.1, "Earlier rule text");
        assert_eq!(row.2, "first decision");
        assert_eq!(row.3, "[]");
    });
}

#[test]
fn a_journal_quote_can_supply_the_link_when_history_has_no_evidence() {
    let f = Fixture::new();
    backup_preserves_two_chat_links(&f);
    let old = db(&f.undo);
    memory(
        &old,
        1,
        ("project", PROJECT),
        "Rule with journal evidence",
        2,
    );
    history(&old, 1, "journal evidence", &json!([]));
    let first = linked_quote("first decision", "journal-only quote");
    journal(
        &old,
        "journal evidence",
        json!({}),
        json!({"evidence": first}),
        json!({}),
    );
    drop(old);

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let before = |db: &Connection| {
            json_column(
                db,
                "SELECT json_extract(before_json,'$.evidence') FROM memory_journal",
            )
        };
        assert_eq!(before(db), first);
        assert_eq!(
            json_column(db, "SELECT receipt_json FROM memory_journal"),
            json!({"restoredDecisionKey":"first decision"})
        );
        crate::retire::delete::erase_chat(db, "first chat", HARNESS.into(), None).unwrap();
        assert_eq!(
            before(db),
            json!({"restoredDecisionKey":"first decision","originalEvidence":[{"ordinal":1}]})
        );
    });
}

#[test]
fn carried_journal_cannot_redirect_history_to_a_different_chat() {
    let f = Fixture::new();
    backup_preserves_two_chat_links(&f);
    let old = db(&f.undo);
    memory(&old, 1, ("project", PROJECT), "Rule quoting two chats", 2);
    let first = linked_quote("first decision", "history quote");
    let second = linked_quote("second decision", "unrelated journal quote");
    history(&old, 1, "changed decision", &first);
    journal(
        &old,
        "changed decision",
        json!({}),
        json!({"evidence":first}),
        json!({"evidence":second}),
    );
    drop(old);

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let live_evidence =
            |db: &Connection| json_column(db, "SELECT evidence_json FROM memory_history");
        let before = |db: &Connection| {
            json_column(
                db,
                "SELECT json_extract(before_json,'$.evidence') FROM memory_journal",
            )
        };
        assert_eq!(live_evidence(db), first);
        assert_eq!(before(db), first);
        assert_eq!(
            json_column(
                db,
                "SELECT json_extract(after_json,'$.evidence') FROM memory_journal"
            ),
            json!([])
        );
        assert_eq!(
            json_column(db, "SELECT receipt_json FROM memory_journal"),
            json!({"restoredDecisionKey":"first decision"})
        );
        crate::retire::delete::erase_chat(db, "first chat", HARNESS.into(), None).unwrap();
        let scrubbed =
            json!({"restoredDecisionKey":"first decision","originalEvidence":[{"ordinal":1}]});
        assert_eq!(live_evidence(db), scrubbed);
        assert_eq!(before(db), scrubbed);
    });
}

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
