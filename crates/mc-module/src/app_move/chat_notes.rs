//! A used chat keeps its numbering. Copy new notes without their old message anchors.

use rusqlite::{params, types::Value, Connection, OptionalExtension, TransactionBehavior};

use crate::import::origins::{MoveOwner, SourceKey};
use crate::legacy_projects::IMPORT_BATCH;

use super::units::Key;

const TABLE: &str = "app_move_session_notes";

pub(super) fn bring(
    old: &Connection,
    dest: &mut Connection,
    id: &str,
    key: &Key,
    target: &str,
) -> rusqlite::Result<()> {
    let mut read = old.prepare(
        "SELECT id,content,created_at,updated_at,status,json_array(id,content,created_at) FROM notes
         WHERE session_id=?1 AND (harness=?2 OR (?2='opencode2' AND harness='opencode'))
           AND type='session' AND id>?3 ORDER BY id LIMIT ?4",
    )?;
    let project = dest
        .query_row(
            "SELECT project_path FROM session_projects WHERE session_id=?1 AND harness=?2
           ORDER BY updated_at DESC LIMIT 1",
            params![target, key.app],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let mut after = i64::MIN;
    loop {
        let notes: Vec<_> = read
            .query_map(
                params![key.source, key.app, after, IMPORT_BATCH as i64],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Value>(2)?,
                        r.get::<_, Value>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        let Some(last) = notes.last() else {
            return Ok(());
        };
        after = last.0;
        let tx = dest.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (_, content, created, updated, status, source) in notes {
            // The old plugin can rewrite a note without giving it a new ID.
            // A receipt prevents replaying the same text, not carrying a revision.
            let origin = SourceKey {
                namespace: target,
                table: TABLE,
                key: &source,
            };
            if origin.find(&tx)?.is_some() {
                continue;
            }
            let note = tx.prepare_cached(
                "INSERT INTO main.notes (session_id,harness,type,content,created_at,updated_at,status,project_path)
                 SELECT ?1,?2,'session',?3,?4,?5,?6,?7
                 WHERE NOT EXISTS (SELECT 1 FROM main.notes WHERE session_id=?1 AND harness=?2
                                     AND type='session' AND content=?3 AND created_at IS ?4)
                 RETURNING id",
            )?.query_row(params![target, key.app, content, created, updated, status, project], |r| r.get::<_, i64>(0)).optional()?;
            if let Some(note) = note {
                origin.record_copy(
                    &tx,
                    &note.to_string(),
                    id,
                    Some(MoveOwner {
                        id,
                        kind: key.kind,
                        source: &key.source,
                    }),
                )?;
            }
        }
        tx.commit()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rewritten_session_note_with_the_same_id_can_join_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let mut dest = Connection::open(path).unwrap();
        let old = Connection::open_in_memory().unwrap();
        old.execute_batch(
            "CREATE TABLE notes(id INTEGER PRIMARY KEY, session_id TEXT, harness TEXT,
              type TEXT, content TEXT, created_at INTEGER, updated_at INTEGER, status TEXT);
            INSERT INTO notes VALUES(1,'old','pi','session','First wording',10,10,'active');",
        )
        .unwrap();
        let key = Key::new("chat", "pi", "old");
        for content in ["First wording", "Corrected wording"] {
            old.execute("UPDATE notes SET content=?1 WHERE id=1", [content])
                .unwrap();
            for _ in 0..2 {
                bring(&old, &mut dest, "move", &key, "new").unwrap();
            }
        }
        let copies: String = dest
            .query_row(
                "SELECT group_concat(content, ',') FROM (SELECT content FROM notes ORDER BY id)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(copies, "First wording,Corrected wording");
    }
}
