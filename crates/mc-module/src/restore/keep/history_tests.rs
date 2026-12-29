use super::*;

use crate::memory_writes::{self as mw, person};

fn writer() -> mw::Writer<'static> {
    mw::Writer {
        harness: HARNESS,
        session: "chat",
        project: PROJECT,
        authority: None,
        line: None,
    }
}

fn owner() -> person::OwnerRef {
    person::OwnerRef {
        level: "project".into(),
        owner_id: PROJECT.into(),
    }
}

fn save(conn: &mut Connection, text: &str) -> i64 {
    mw::save(conn, &writer(), "CONSTRAINTS", text)
        .unwrap()
        .memory_id
        .unwrap()
}

fn target(conn: &Connection, id: i64) -> person::Target {
    person::Target {
        id,
        revision: mw::get_memory(conn, id).unwrap().unwrap().revision,
    }
}

fn try_restore(conn: &mut Connection, id: i64) -> Result<(), String> {
    let reader = mc_db::memory_profile::visibility::Reader::for_session(None);
    mw::restore::restore(mw::immediate(conn).unwrap(), PROJECT, id, None, &reader)
}

#[test]
fn carried_replica_edit_protects_the_new_memory_number_without_a_history_row() {
    use mc_db::keeper_protect::{record_replica_edit, PERSON_EDIT};

    let f = Fixture::new();
    let old = db(&f.undo);
    let id = 1;
    let global = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.m1";
    memory(&old, id, ("project", PROJECT), "Remote correction", 4);
    old.execute(
        "UPDATE memories SET global_id = ?1 WHERE id = ?2",
        params![global, id],
    )
    .unwrap();
    assert!(record_replica_edit(&old, id, global, 3, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap());
    let backup = db(&f.backup);
    memory(
        &backup,
        id,
        ("project", "other"),
        "Unrelated backup rule",
        4,
    );
    drop((old, backup));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let provenance = |text| {
            db.query_row(
                &format!("SELECT m.id, {PERSON_EDIT} FROM memories m WHERE content = ?1"),
                [text],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
            )
            .unwrap()
        };
        let (here, protected) = provenance("Remote correction");
        assert_ne!(here, id);
        assert!(protected);
        assert_eq!(provenance("Unrelated backup rule"), (id, false));
        let receipt = db
            .query_row(
                "SELECT receipt_json FROM memory_journal WHERE operation = 'replica_person_edit'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&receipt).unwrap(),
            json!({
                "memoryId": here, "globalId": global, "revision": 3,
                "boxId": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            })
        );
    });
}

#[test]
fn carried_archive_keeps_its_writer_and_previous_status() {
    let f = Fixture::new();
    let mut old = db(&f.undo);
    mc_db::memory_profile::visibility::install_sql(&old).unwrap();
    let agent = save(&mut old, "Agent archived");
    let person = save(&mut old, "Person archived");
    old.execute(
        "UPDATE memories SET status='permanent' WHERE id=?1",
        [agent],
    )
    .unwrap();
    let revision = target(&old, agent).revision;
    mw::mutate(
        &mut old,
        &writer(),
        &mw::Change {
            operation: mw::Operation::Archive,
            targets: &[(agent, revision)],
            content: None,
            category: None,
            reason: Some("not needed"),
        },
    )
    .unwrap();
    let target = target(&old, person);
    person::set_status(&mut old, &owner(), &[target], person::Status::Archive).unwrap();

    let backup = db(&f.backup);
    memory(&backup, 10, ("project", "other"), "Backup rule", 4);
    let (old_id, old_key): (i64, String) = old.query_row(
        "SELECT j.id, j.decision_key FROM memory_journal j JOIN memory_history h USING(decision_key)
           WHERE h.memory_id=?1 AND json_extract(h.after_json,'$.snapshot.status')='archived'",
        [agent], |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap();
    backup.execute(
        "INSERT INTO memory_journal(id,project_path,decision_key,operation,receipt_json,applied_at,after_json)
         VALUES (?1,'other',?2,'unrelated','{}',1,'{\"writer\":\"dashboard\"}')",
        params![old_id, old_key],
    ).unwrap();
    let reserved = "carried:restore:run:rr_keep_fixture:kept:memories:";
    backup.execute(
        "INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key)
         VALUES (10,0,'',1,'backup','[]','[]',?1 || '1')", [reserved],
    ).unwrap();
    backup.execute(
        "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at)
         VALUES ('other',?1 || '2','backup','{}',1)", [reserved],
    ).unwrap();
    backup.execute(
        "INSERT INTO memory_decision_receipts(decision_key,project_path,receipt_json,resolved_at)
         VALUES (?1 || '3','other','{}',1)", [reserved],
    ).unwrap();
    drop((old, backup));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let id = |db: &Connection, text| db.query_row("SELECT id FROM memories WHERE content=?1", [text], |r| r.get::<_, i64>(0)).unwrap();
        let agent = id(db, "Agent archived");
        let person = id(db, "Person archived");
        try_restore(db, agent).unwrap();
        assert_eq!(mw::get_memory(db, agent).unwrap().unwrap().status, "permanent");
        assert!(try_restore(db, person).unwrap_err().contains("a person archived this memory"));
        assert_eq!(mw::get_memory(db, person).unwrap().unwrap().status, "archived");
        let (id, key, operation): (i64, String, String) = db.query_row(
            "SELECT j.id, j.decision_key, j.operation FROM memory_history h JOIN memory_journal j USING(decision_key)
             WHERE h.memory_id=?1 AND json_extract(h.after_json,'$.snapshot.status')='archived'",
            [agent], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_ne!(id, old_id);
        assert_ne!(key, old_key);
        assert_eq!(operation, "ctx_memory_archive");
        assert!(db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM memory_history WHERE memory_id<>10
               AND decision_key IN (?1 || '1',?1 || '2',?1 || '3'))",
            [reserved], |r| r.get::<_, bool>(0),
        ).unwrap());
        let operation: String = db.query_row("SELECT operation FROM memory_journal WHERE id=?1 AND decision_key=?2", params![old_id, old_key], |r| r.get(0)).unwrap();
        assert_eq!(operation, "unrelated");
    });
}

#[test]
fn carried_batch_decision_names_only_the_new_memory_ids() {
    let f = Fixture::new();
    let mut old = db(&f.undo);
    let carried = save(&mut old, "Local rule");
    let overlap = save(&mut old, "Common rule");
    let backup = db(&f.backup);
    for (id, text) in [(overlap, "Common rule"), (10, "Backup rule")] {
        memory(&backup, id, ("project", PROJECT), text, 4);
    }
    let category: String = old
        .query_row(
            "SELECT category FROM memories WHERE id=?1",
            [overlap],
            |r| r.get(0),
        )
        .unwrap();
    backup
        .execute(
            "UPDATE memories SET category=?2 WHERE id=?1",
            params![overlap, category],
        )
        .unwrap();
    let targets = [target(&old, carried), target(&old, overlap)];
    person::set_status(&mut old, &owner(), &targets, person::Status::Archive).unwrap();
    old.execute(
        "INSERT INTO memory_successor_links(source_id,successor_id,decision_key)
         SELECT ?1,?2,h.decision_key FROM memory_history h JOIN memory_journal j USING(decision_key)
         WHERE h.memory_id=?1 AND j.operation='person_archive'",
        params![carried, overlap],
    )
    .unwrap();
    drop((old, backup));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let (id, key, operation, sources, before, after, receipt): (_, String, String, String, String, String, String) = db.query_row(
            "SELECT m.id,h.decision_key,j.operation,h.source_ids_json,j.before_json,j.after_json,j.receipt_json
             FROM memories m JOIN memory_history h ON h.memory_id=m.id JOIN memory_journal j USING(decision_key)
             WHERE m.content='Local rule' AND j.operation='person_archive'",
            [], |r| Ok((r.get::<_, i64>(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)),
        ).unwrap();
        assert_ne!(id, carried);
        assert_eq!(operation, "person_archive");
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_successor_links WHERE source_id=?1 AND successor_id=?2 AND decision_key=?3)",
            params![id, overlap, key], |r| r.get::<_, bool>(0),
        ).unwrap());
        let decode = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(decode(&sources), json!([id]));
        assert_eq!(decode(&receipt)["memoryIds"], json!([id]));
        for data in [before, after] {
            let data = decode(&data);
            assert_eq!(data["decisionKey"], key);
            assert_eq!(data["rows"].as_array().unwrap().len(), 1);
            let row = &data["rows"][0];
            assert_eq!(row["memoryId"], id);
            assert_eq!(row["before"]["id"], id);
            assert_eq!(row["after"]["id"], id);
            assert_eq!(row["before"]["status"], "active");
            assert_eq!(row["after"]["status"], "archived");
        }
        assert_eq!(mw::get_memory(db, overlap).unwrap().unwrap().status, "active");
    });
}

#[test]
fn a_missing_archive_writer_cannot_come_from_a_backup_decision_with_the_same_key() {
    let f = Fixture::new();
    let mut old = db(&f.undo);
    let id = save(&mut old, "Local archived rule");
    let revision = target(&old, id).revision;
    mw::mutate(
        &mut old,
        &writer(),
        &mw::Change {
            operation: mw::Operation::Archive,
            targets: &[(id, revision)],
            content: None,
            category: None,
            reason: Some("not needed"),
        },
    )
    .unwrap();
    let archive: String = old.query_row(
        "SELECT decision_key FROM memory_history WHERE memory_id=?1 AND json_extract(after_json,'$.snapshot.status')='archived'",
        [id], |r| r.get(0),
    ).unwrap();
    old.execute(
        "DELETE FROM memory_journal WHERE decision_key=?1",
        [&archive],
    )
    .unwrap();
    drop(old);
    let backup = db(&f.backup);
    memory(&backup, 10, ("project", "other"), "Backup rule", 4);
    backup.execute(
        "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,after_json)
         VALUES ('other',?1,'ctx_memory_archive','{}',1,'{\"writer\":\"ctx_memory\"}')",
        [&archive],
    ).unwrap();
    drop(backup);

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let id = db
            .query_row(
                "SELECT id FROM memories WHERE content='Local archived rule'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert!(try_restore(db, id)
            .unwrap_err()
            .contains("no record of who archived it"));
        assert_eq!(mw::get_memory(db, id).unwrap().unwrap().status, "archived");
    });
}

#[test]
fn carried_history_snapshots_and_journal_mappings_name_only_new_rows() {
    let f = Fixture::new();
    let old = db(&f.undo);
    let backup = db(&f.backup);
    for (id, name) in [(1, "First rule"), (2, "Second rule"), (3, "Backup's rule")] {
        memory(&old, id, ("project", PROJECT), name, 2);
    }
    memory(&backup, 3, ("project", PROJECT), "Backup's rule", 4);
    memory(
        &backup,
        10,
        ("project", PROJECT),
        "Unrelated backup rule",
        4,
    );
    let before = json!({"id":1,"status":"active","supersededByMemoryId":2,"overridesMemoryId":3,"mergedFrom":"[2,3]"});
    let after = json!({"id":1,"status":"archived","supersededByMemoryId":3,"overridesMemoryId":2,"mergedFrom":"[3]"});
    for (id, before, after) in [
        (1, &before, &after),
        (2, &json!({"id":2}), &json!({"id":2})),
    ] {
        old.execute(
            "INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key,before_json,after_json)
             VALUES (?1,0,'',10,'write','[]','[1,2,3]','batch decision',?2,?3)",
            params![id, json!({"version":1,"snapshot":before}).to_string(), json!({"version":1,"snapshot":after}).to_string()],
        ).unwrap();
    }
    let decision = json!({
        "rows": [{"memoryId":1,"before":before,"after":after}, {"memoryId":3,"after":{"id":3}}],
        "mappings": [{"memoryId":2,"role":"source"},{"memoryId":3,"role":"excluded"}],
        "writer":"dreamer:test",
    });
    let receipt = json!({"memoryId":1,"survivorId":3,"supersededIds":[2,3]});
    old.execute(
        "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,before_json,after_json)
         VALUES (?1,'batch decision','archive',?2,10,?3,?3)",
        params![PROJECT, receipt.to_string(), decision.to_string()],
    ).unwrap();
    drop((old, backup));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let decode = |row: &rusqlite::Row<'_>, index| -> rusqlite::Result<serde_json::Value> {
            let text: String = row.get(index)?;
            Ok(serde_json::from_str(&text).unwrap())
        };
        let id = |content| db.query_row("SELECT id FROM memories WHERE content=?1", [content], |r| r.get::<_, i64>(0)).unwrap();
        let (first, second) = (id("First rule"), id("Second rule"));
        assert_ne!((first, second), (1, 2));
        let (before, after) = db.query_row("SELECT before_json,after_json FROM memory_history WHERE memory_id=?1", [first],
            |r| Ok((decode(r,0)?,decode(r,1)?))).unwrap();
        let expected_before = json!({"id":first,"status":"active","supersededByMemoryId":second,"overridesMemoryId":null,"mergedFrom":json!([second]).to_string()});
        let expected_after = json!({"id":first,"status":"archived","supersededByMemoryId":null,"overridesMemoryId":second,"mergedFrom":null});
        assert_eq!(before["snapshot"], expected_before);
        assert_eq!(after["snapshot"], expected_after);
        let (receipt, before, after) = db.query_row("SELECT receipt_json,before_json,after_json FROM memory_journal", [],
            |r| Ok((decode(r,0)?,decode(r,1)?,decode(r,2)?))).unwrap();
        assert_eq!(receipt, json!({"memoryId":first,"survivorId":null,"supersededIds":[second]}));
        for body in [before, after] {
            assert_eq!(body["rows"], json!([{"memoryId":first,"before":expected_before,"after":expected_after}]));
            assert_eq!(body["mappings"], json!([{"memoryId":second,"role":"source"}]));
            assert_eq!(body["writer"], "dreamer:test");
        }
    });
}

#[test]
fn restore_keeps_a_persons_correction_protected_from_maintenance() {
    let f = Fixture::new();
    let mut old = db(&f.undo);
    let automatic = save(&mut old, "Automatic fact");
    let target = target(&old, automatic);
    person::edit(
        &mut old,
        &owner(),
        target,
        &person::Edit {
            content: Some("Person correction".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let protected = |conn: &Connection, id| {
        [mw::PROTECTED, mc_db::keeper_protect::PROTECTED].map(|predicate| {
            conn.query_row(
                &format!("SELECT {predicate} FROM memories m WHERE m.id=?1"),
                [id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
        })
    };
    assert_eq!(protected(&old, automatic), [true; 2]);
    drop(old);
    memory(&db(&f.backup), 10, ("project", "other"), "Backup rule", 4);
    let (context, _) = f.finish();
    context.with_connection(|db| {
        let id = db
            .query_row(
                "SELECT id FROM memories WHERE content='Person correction'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_ne!(id, automatic);
        assert_eq!(protected(db, id), [true; 2]);
    });
}
