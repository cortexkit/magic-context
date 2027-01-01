//! A saved write names only rows that discovery actually saw. A worker can
//! add a row under the old name even after discovery hands off the plan.

use super::*;

// Renaming a summary also updates its history revision. Bound the work in
// one statement so that even a costly group yields to the next writer.
const ROWS_PER_WRITE: usize = 64;

pub(super) fn rowids(
    plan: &Plan,
    table: &str,
    column: &str,
    harness: bool,
    source: (&str, &str),
    target: (&str, &str),
    rows: &[i64],
) -> Result<(), String> {
    let keep_words = if table == "compartments" {
        format!(
            ",{}",
            crate::context_migrations::summary_words_128::keep_key_on_rename()
        )
    } else {
        String::new()
    };
    let sets = Sets::new(table, column, harness, &keep_words, "rowid", "value");
    plan.phase(&format!("rekey/{table}"));
    for chunk in rows.chunks(ROWS_PER_WRITE) {
        sets.write(plan, source, target, chunk)?;
    }
    Ok(())
}

pub(super) fn primary_keys(
    conn: &Connection,
    plan: &Plan,
    table: &str,
    column: &str,
    harness: bool,
    source: (&str, &str),
    target: (&str, &str),
) -> Result<(), String> {
    let keys: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk>0 ORDER BY pk")
        .and_then(|mut s| s.query_map([table], |r| r.get(0))?.collect())
        .map_err(|e| e.to_string())?;
    let names = keys
        .iter()
        .map(|name| move_batches::quoted(name))
        .collect::<Vec<_>>()
        .join(",");
    let fields = (0..keys.len())
        .map(|i| format!("json_extract(value, '$[{i}]')"))
        .collect::<Vec<_>>()
        .join(",");
    let filter = if harness {
        format!("{column}=?1 AND harness=?2")
    } else {
        format!("{column}=?1 AND ?2 IS NOT NULL")
    };
    let mut statement = conn
        .prepare(&format!(
            "SELECT {names} FROM {} WHERE {filter} ORDER BY {names}",
            move_batches::quoted(table)
        ))
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map(params![source.1, source.0], |row| {
            (0..keys.len())
                .map(|i| match row.get_ref(i)? {
                    rusqlite::types::ValueRef::Integer(n) => Ok(Value::from(n)),
                    rusqlite::types::ValueRef::Text(_) => row.get::<_, String>(i).map(Value::from),
                    _ => Err(rusqlite::Error::InvalidQuery),
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|e| e.to_string())?;
    let sets = Sets::new(table, column, harness, "", &format!("({names})"), &fields);
    plan.phase(&format!("rekey/{table}"));
    let mut chunk = Vec::with_capacity(ROWS_PER_WRITE);
    for row in rows {
        chunk.push(row.map_err(|e| e.to_string())?);
        if chunk.len() == ROWS_PER_WRITE {
            sets.write(plan, source, target, &chunk)?;
            chunk.clear();
        }
    }
    if !chunk.is_empty() {
        sets.write(plan, source, target, &chunk)?;
    }
    Ok(())
}

struct Sets {
    update: String,
    warm: String,
    harness: bool,
}

impl Sets {
    fn new(
        table: &str,
        column: &str,
        harness: bool,
        keep_words: &str,
        key: &str,
        fields: &str,
    ) -> Self {
        let table = move_batches::quoted(table);
        // Keep the owner check, but make SQLite seek the saved rowids instead
        // of scanning the remaining owner's rows through its session index
        // for every group. WITHOUT ROWID tables already seek their full key.
        let owner = if key == "rowid" { "+" } else { "" };
        let (assign, identity) = if harness {
            (
                format!("{column}=?1,harness=?2{keep_words}"),
                format!(
                    "{owner}{column}=?4 AND {owner}harness=?5 AND {key} IN (SELECT {fields} FROM json_each(?3))"
                ),
            )
        } else {
            (
                format!("{column}=?1"),
                format!("{owner}{column}=?3 AND {key} IN (SELECT {fields} FROM json_each(?2))"),
            )
        };
        Self {
            update: format!("UPDATE {table} SET {assign} WHERE {identity}"),
            warm: format!("SELECT * FROM {table} WHERE {identity}"),
            harness,
        }
    }

    fn write<T: serde::Serialize + ?Sized>(
        &self,
        plan: &Plan,
        source: (&str, &str),
        target: (&str, &str),
        keys: &T,
    ) -> Result<(), String> {
        let keys = serde_json::to_string(keys).map_err(|e| e.to_string())?;
        if self.harness {
            plan.execute_rekey(
                &self.update,
                &self.warm,
                params![target.1, target.0, keys, source.1, source.0],
            )
        } else {
            plan.execute_rekey(&self.update, &self.warm, params![target.1, keys, source.1])
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_rekey_statements_seek_by_the_saved_keys() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE rowids(session_id TEXT, harness TEXT, body TEXT);
             CREATE INDEX by_owner ON rowids(session_id, harness);
             CREATE TABLE keyed(session_id TEXT, harness TEXT, id TEXT, part INTEGER,
                 PRIMARY KEY(id, part)) WITHOUT ROWID;
             ANALYZE;
             INSERT INTO sqlite_stat1 VALUES ('rowids','by_owner','500000 10 5');
             ANALYZE sqlite_schema;",
        )
        .unwrap();
        for (sql, found) in [
            (
                Sets::new("rowids", "session_id", true, "", "rowid", "value"),
                "SEARCH rowids USING INTEGER PRIMARY KEY (rowid=?)",
            ),
            (
                Sets::new(
                    "keyed",
                    "session_id",
                    true,
                    "",
                    "(id,part)",
                    "json_extract(value,'$[0]'),json_extract(value,'$[1]')",
                ),
                "SEARCH keyed USING PRIMARY KEY (id=? AND part=?)",
            ),
        ] {
            for statement in [sql.warm, sql.update] {
                let plan: Vec<String> = conn
                    .prepare(&format!("EXPLAIN QUERY PLAN {statement}"))
                    .unwrap()
                    .query_map(params!["new", "to", "[]", "old", "from"], |r| r.get(3))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert!(
                    plan.iter().any(|detail| detail == found),
                    "{statement}: {plan:?}"
                );
            }
        }
    }

    #[test]
    fn primary_key_sets_preserve_discovery_membership_and_sql_types() {
        use crate::move_in::tests::writer;
        let _clock = writer::fixed_clock(writer::Clock::Stop, 1);
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute_batch(
            "CREATE TABLE rekey_fixture(session_id TEXT, harness TEXT, key BLOB, serial INTEGER,
                 PRIMARY KEY(key, serial)) WITHOUT ROWID;
             INSERT INTO rekey_fixture VALUES ('old','source','a''b',1),('old','source',1,2),('old','source','1',2);
             INSERT INTO rekey_fixture VALUES ('other','source',1,3);",
        ).unwrap();
        let plan = Plan::default();
        primary_keys(
            &conn,
            &plan,
            "rekey_fixture",
            "session_id",
            true,
            ("source", "old"),
            ("target", "new"),
        )
        .unwrap();
        conn.execute_batch("INSERT INTO rekey_fixture VALUES ('old','source',1,4)")
            .unwrap();
        let progress = super::super::progress_key("source", "old");
        plan.stage(&mut conn, &progress, serde_json::json!({}))
            .unwrap();
        assert!(move_batches::resume(&mut conn, &progress).unwrap());
        let outcome = conn.prepare("SELECT session_id, harness, typeof(key), serial FROM rekey_fixture ORDER BY serial, typeof(key)").unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))).unwrap()
            .collect::<Result<Vec<_>, _>>().unwrap();
        let expected = [
            ("new", "target", "text", 1),
            ("new", "target", "integer", 2),
            ("new", "target", "text", 2),
            ("other", "source", "integer", 3),
            ("old", "source", "integer", 4),
        ]
        .map(|(session, harness, kind, serial)| {
            (
                session.to_owned(),
                harness.to_owned(),
                kind.to_owned(),
                serial,
            )
        });
        assert_eq!(outcome, expected);
        crate::move_in::tests::summary_word_integrity(&conn);
    }
}
