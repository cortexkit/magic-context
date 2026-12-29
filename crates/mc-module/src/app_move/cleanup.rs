//! Remove just the destinations the move recorded, one short batch at a time.

use std::path::Path;

use rusqlite::{params, Connection, TransactionBehavior};

use crate::import::origins::{delete_destination, destination_stamp, CopyProof};
use crate::legacy_projects::IMPORT_BATCH;

use super::state::{self, encode, json_column, now, Totals};
use super::units::Key;
use super::unmanaged::Removed;
use super::wire::Left;

struct Copy {
    row: i64,
    table: String,
    target: String,
    proof: CopyProof,
}

pub(super) fn remove_scope(
    path: &Path,
    id: &str,
    scope: Option<&Key>,
    protect: bool,
) -> rusqlite::Result<()> {
    let mut conn = state::write(path)?;
    // Drop children first. In give-up, a child a Fonso added or edited can
    // then be seen before deleting its parent would cascade to it.
    for parent in [false, true] {
        loop {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let copies: Vec<Copy> = tx
                .prepare_cached(
                    "SELECT rowid,source_table,destination_key,app_move_copy FROM mc_import_origins
                  WHERE app_move_id=?1 AND (source_table IN ('memories','user_memories'))=?2
                    AND (?3 IS NULL OR (json_extract(app_move_copy,'$.kind')=?3
                                        AND json_extract(app_move_copy,'$.source')=?4))
                  ORDER BY rowid LIMIT ?5",
                )?
                .query_map(
                    params![
                        id,
                        parent,
                        scope.map(|key| key.kind),
                        scope.map(|key| &key.source),
                        IMPORT_BATCH as i64
                    ],
                    |r| {
                        Ok(Copy {
                            row: r.get(0)?,
                            table: r.get(1)?,
                            target: r.get(2)?,
                            proof: json_column(r, 3)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<_>>()?;
            if copies.is_empty() {
                break;
            }
            let mut kept = Vec::new();
            for copy in &copies {
                let current = if copy.proof.stamp.is_some() {
                    destination_stamp(&tx, &copy.table, &copy.target)?
                } else {
                    None
                };
                if current.is_some()
                    && protect
                    && (current != copy.proof.stamp || (parent && has_children(&tx, &copy.target)?))
                {
                    kept.push(kept_kind(&tx, copy)?);
                    // A kept row is still known to a later ordinary import.
                    tx.execute("UPDATE mc_import_origins SET app_move_id=NULL,app_move_copy=NULL WHERE rowid=?1", [copy.row])?;
                } else {
                    if current.is_some() {
                        delete_destination(&tx, &copy.table, &copy.target)?;
                    }
                    tx.execute("DELETE FROM mc_import_origins WHERE rowid=?1", [copy.row])?;
                }
            }
            if !kept.is_empty() {
                let mut record =
                    state::load(&tx, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                for kind in kept {
                    tally(&mut record.totals, kind, "changed_since".into());
                }
                tx.execute(
                    "UPDATE app_moves SET totals=?2,updated_at_ms=?3 WHERE move_id=?1",
                    params![id, encode(&record.totals)?, now()],
                )?;
            }
            tx.commit()?;
        }
    }
    Ok(())
}

fn tally(totals: &mut Totals, kind: String, reason: String) {
    if let Some(left) = totals
        .left
        .iter_mut()
        .find(|row| row.kind == kind && row.reason == reason)
    {
        left.count += 1;
    } else {
        totals.left.push(Left {
            reason,
            kind,
            count: 1,
        });
    }
}

pub(super) fn record_projects(path: &Path, id: &str, result: Removed) -> rusqlite::Result<()> {
    let mut conn = state::write(path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut record = state::load(&tx, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    record.totals.removal_checked.extend(result.removed);
    for kept in result.kept {
        if record.totals.removal_checked.insert(kept.project_id) && kept.reason != "not_found" {
            tally(&mut record.totals, "project".into(), kept.reason);
        }
    }
    tx.execute(
        "UPDATE app_moves SET totals=?2,updated_at_ms=?3 WHERE move_id=?1",
        params![id, encode(&record.totals)?, now()],
    )?;
    tx.commit()
}

fn has_children(conn: &Connection, target: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT
        EXISTS(SELECT 1 FROM memory_verifications WHERE memory_id=CAST(?1 AS INTEGER)) OR
        EXISTS(SELECT 1 FROM memory_embeddings WHERE memory_id=CAST(?1 AS INTEGER)) OR
        EXISTS(SELECT 1 FROM memory_history WHERE memory_id=CAST(?1 AS INTEGER)) OR
        EXISTS(SELECT 1 FROM memory_clause_evidence WHERE memory_id=CAST(?1 AS INTEGER)) OR
        EXISTS(SELECT 1 FROM memory_successor_links WHERE source_id=CAST(?1 AS INTEGER) OR successor_id=CAST(?1 AS INTEGER)) OR
        EXISTS(SELECT 1 FROM memory_conflict_links WHERE left_id=CAST(?1 AS INTEGER) OR right_id=CAST(?1 AS INTEGER))")?
        .query_row([target], |r| r.get(0))
}

fn kept_kind(conn: &Connection, copy: &Copy) -> rusqlite::Result<String> {
    let kind = match copy.table.as_str() {
        "memories" | "user_memories" => conn
            .prepare_cached(
                "SELECT CASE WHEN status='archived' THEN 'archived_memory' ELSE 'memory' END
               FROM memories WHERE id=CAST(?1 AS INTEGER)",
            )?
            .query_row([&copy.target], |r| r.get(0))?,
        "notes" => conn
            .prepare_cached(
                "SELECT CASE WHEN status='dismissed' THEN 'dismissed_note' ELSE 'note' END
               FROM notes WHERE id=CAST(?1 AS INTEGER)",
            )?
            .query_row([&copy.target], |r| r.get(0))?,
        "primers" => "primer".into(),
        _ => copy.table.clone(),
    };
    Ok(kind)
}
