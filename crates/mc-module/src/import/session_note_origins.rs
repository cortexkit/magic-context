//! Offline moves remember which wording of a session note has already arrived.

use rusqlite::{params, Connection, Transaction, TransactionBehavior};

use super::origins::{MoveOwner, SourceKey};
use crate::legacy_projects::IMPORT_BATCH;

pub(super) const TABLE: &str = "app_move_session_notes";

// Replaying a note whose original wording was edited or deleted locally
// must not resurrect it. A new wording in the source is a different copy.
pub(crate) const SOURCE_KEY_SQL: &str = "json_array(id,content,created_at)";

pub(crate) fn rename(conn: &Connection, from: &str, to: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE mc_import_origins SET namespace=?2 WHERE namespace=?1 AND source_table=?3",
        params![from, to, TABLE],
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Writer<'a> {
    target: &'a str,
    owner: MoveOwner<'a>,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(target: &'a str, id: &'a str, source: &'a str) -> Self {
        Self {
            target,
            owner: MoveOwner {
                id,
                kind: "chat",
                source,
            },
        }
    }

    fn key<'key>(&'key self, source: &'key str) -> SourceKey<'key> {
        SourceKey {
            namespace: self.target,
            table: TABLE,
            key: source,
        }
    }

    pub(crate) fn contains(&self, tx: &Transaction<'_>, source: &str) -> rusqlite::Result<bool> {
        Ok(self.key(source).find(tx)?.is_some())
    }

    pub(crate) fn record(
        &self,
        tx: &Transaction<'_>,
        source: &str,
        destination: i64,
    ) -> rusqlite::Result<()> {
        self.key(source).record_copy(
            tx,
            &destination.to_string(),
            self.owner.id,
            Some(self.owner),
        )
    }
}

pub(crate) enum Retire<'a> {
    Clear { harness: &'a str },
    Forget { owner: &'a str },
    Reassign { owner: &'a str, earlier: &'a str },
}

pub(crate) fn retire(
    db: &mut Connection,
    target: &str,
    action: Retire<'_>,
) -> rusqlite::Result<()> {
    let owner = match action {
        Retire::Clear { .. } => None,
        Retire::Forget { owner } | Retire::Reassign { owner, .. } => Some(owner),
    };
    let mut after = String::new();
    loop {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<(i64, String, String)> = tx
            .prepare_cached(
                "SELECT rowid,destination_key,source_key FROM mc_import_origins
              WHERE namespace=?1 AND source_table=?2 AND source_key>?3
                AND (?4 IS NULL OR app_move_id=?4) ORDER BY source_key LIMIT ?5",
            )?
            .query_map(
                params![target, TABLE, after, owner, IMPORT_BATCH as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        for (row, key, _) in &rows {
            match action {
                Retire::Clear { harness } => {
                    // Clearing an unopened payload already removes its notes,
                    // including local edits. Remove each receipt with its row.
                    tx.prepare_cached("DELETE FROM notes WHERE id=CAST(?1 AS INTEGER) AND session_id=?2 AND harness=?3 AND type='session'")?
                        .execute(params![key, target, harness])?;
                }
                Retire::Reassign { earlier, .. } => {
                    tx.prepare_cached(
                        "UPDATE mc_import_origins SET import_id=?2,app_move_id=?2 WHERE rowid=?1",
                    )?
                    .execute(params![row, earlier])?;
                    continue;
                }
                Retire::Forget { .. } => (),
            }
            tx.prepare_cached("DELETE FROM mc_import_origins WHERE rowid=?1")?
                .execute([row])?;
        }
        tx.commit()?;
        if rows.len() < IMPORT_BATCH {
            return Ok(());
        }
        after = rows.into_iter().last().expect("full batch").2;
    }
}
