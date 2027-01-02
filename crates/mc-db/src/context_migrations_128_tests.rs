use super::*;
use crate::context_db::{ContextDb, FRESH_SCHEMA, PLUGIN_SCHEMA_VERSION};
use crate::context_migrations::upgrade_through;
use crate::schema_compat::{self, Compatibility};

fn integrity(conn: &Connection) {
    conn.execute_batch("INSERT INTO compartments_fts(compartments_fts) VALUES('integrity-check')")
        .unwrap();
}

fn schema_dump(conn: &Connection) -> std::collections::BTreeMap<String, String> {
    conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn old_hits(conn: &Connection, session: &str) -> Vec<i64> {
    let scope = summary_search_123::SCOPE
        .replace("%h", "'mock'")
        .replace("%s", "?1");
    conn.prepare(&format!(
        "SELECT c.id FROM compartments_fts JOIN compartments c ON c.id=compartments_fts.rowid
          WHERE compartments_fts MATCH ('chat : ' || {scope} || ' AND body : copper')
            AND c.harness='mock' AND c.session_id=?1 ORDER BY c.id"
    ))
    .unwrap()
    .query_map([session], |row| row.get(0))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn migration_128_preserves_a_127_switch_and_rolls_back_to_present_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = crate::context_db::open_connection(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 122).unwrap();
    conn.execute_batch(
        "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,created_at)
         VALUES(1,'old','mock',1,0,0,'title','copper',0),
               (2,'old','mock',2,0,0,'title','copper',0),
               (3,'waiting','mock',1,0,0,'title','copper',0),
               (4,'still-waiting','mock',1,0,0,'title','copper',0);",
    )
    .unwrap();
    upgrade_through(&mut conn, 122, 127).unwrap();
    // The backfill cursor is still pending. The legacy trigger indexes the
    // renamed chat's summaries, while the other chat still awaits backfill.
    conn.execute_batch("UPDATE compartments SET session_id='middle' WHERE session_id='old'")
        .unwrap();
    assert_eq!(old_hits(&conn, "middle"), [1, 2]);
    assert!(old_hits(&conn, "waiting").is_empty());

    let old_schema = schema_dump(&conn);
    upgrade_through(&mut conn, 127, 128).unwrap();
    let new_schema = schema_dump(&conn);
    assert!(old_schema.keys().all(|name| new_schema.contains_key(name)));
    assert_eq!(
        new_schema
            .iter()
            .filter(|(name, sql)| old_schema.get(*name) != Some(*sql))
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        [
            "compartments",
            "compartments_fts_delete",
            "compartments_fts_insert",
            "compartments_fts_update",
            "compartments_fts_words_keys",
        ],
    );
    assert_eq!(
        new_schema["compartments"].replacen(", words_key TEXT,", ",", 1),
        old_schema["compartments"],
    );
    assert_eq!(old_hits(&conn, "middle"), [1, 2]);
    let keep = keep_key_on_rename();
    conn.execute_batch(&format!(
        "UPDATE compartments SET session_id='now', {keep} WHERE session_id='middle';
         UPDATE compartments SET session_id='new-waiting', {keep} WHERE session_id='waiting';"
    ))
    .unwrap();
    assert_eq!(old_hits(&conn, "new-waiting"), [3]);
    assert!(old_hits(&conn, "now").is_empty());
    assert_eq!(
        schema_compat::compare_for_start(&conn, schema_compat::CONTEXT, 128, 127).unwrap(),
        Compatibility::AheadUsable
    );
    assert!(conn
        .query_row(
            "SELECT words_key IS NULL FROM compartments WHERE id=3",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());

    // Replay the old backfill's insertion against the still-pending cursor.
    // Existing entries must not be added again, even under a different name.
    assert!(conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key=?1)",
            [summary_search_123::CURSOR],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    let values = summary_search_123::insert_values("c", &summary_search_123::scope("c"));
    {
        let mut backfill = conn
            .prepare(&format!(
                "INSERT INTO compartments_fts(rowid,title,body,chat)
             SELECT {values} FROM compartments AS c WHERE c.id=?1
               AND NOT EXISTS (SELECT 1 FROM compartments_fts_docsize WHERE id=c.id)"
            ))
            .unwrap();
        for id in [1, 2, 3, 4] {
            assert_eq!(backfill.execute([id]).unwrap(), usize::from(id == 4));
        }
    }
    assert_eq!(old_hits(&conn, "still-waiting"), [4]);
    integrity(&conn);
    let revision = |conn: &Connection| {
        conn.query_row(
            "SELECT version FROM compartment_history_versions WHERE session_id='now'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    let before = revision(&conn);

    // A switch that stopped halfway has saved writes that name the column.
    let saved = format!(
        "{}a switch",
        crate::metadata_keys::move_batches::BATCH_PREFIX
    );
    conn.execute(
        "INSERT INTO schema_migrations_meta(key,value) VALUES(?1,?2)",
        [
            &saved,
            r#"{"writes":[{"sql":"UPDATE compartments SET words_key=NULL"}]}"#,
        ],
    )
    .unwrap();
    for refused in [
        check_rollback_context_128(&path),
        rollback_context_128(&path),
    ] {
        assert!(refused.unwrap_err().starts_with("Finish the chat switch"));
    }
    assert_eq!(live_schema_version(&conn).unwrap(), 128);
    conn.execute("DELETE FROM schema_migrations_meta WHERE key=?1", [&saved])
        .unwrap();
    drop(conn);

    check_rollback_context_128(&path).unwrap();
    rollback_context_128(&path).unwrap();
    let old = Connection::open(&path).unwrap();
    assert_eq!(live_schema_version(&old).unwrap(), 127);
    assert_eq!(old_hits(&old, "now"), [1, 2]);
    assert_eq!(old_hits(&old, "new-waiting"), [3]);
    assert_eq!(revision(&old), before);
    integrity(&old);
    drop(old);

    ContextDb::open(&path).unwrap().with_connection(|conn| {
        assert_eq!(live_schema_version(conn).unwrap(), VERSION);
        assert_eq!(old_hits(conn, "now"), [1, 2]);
        integrity(conn);
    });
}

#[test]
fn a_store_with_many_summaries_gets_its_key_index_later() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = crate::context_db::open_connection(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 127).unwrap();
    conn.execute(
        "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,created_at)
         VALUES(?1,'chat','mock',1,0,0,'title','copper',0)",
        [INDEXED_AT_ONCE + 1],
    )
    .unwrap();
    upgrade_through(&mut conn, 127, 128).unwrap();
    assert!(!schema_dump(&conn).contains_key("compartments_fts_words_keys"));
    drop(conn);

    // The way back doesn't need the index either.
    rollback_context_128(&path).unwrap();
    let mut conn =
        crate::context_db::open_connection(&path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 127);
    conn.execute_batch("UPDATE compartments SET id=1").unwrap();
    upgrade_through(&mut conn, 127, 128).unwrap();
    assert!(schema_dump(&conn).contains_key("compartments_fts_words_keys"));
}
