//! Remove just the destinations the move recorded, one short batch at a time.

use std::path::Path;

use rusqlite::{params, Connection, TransactionBehavior};

use crate::import::origins::{
    delete_destination, destination_exists, destination_fields, destination_stamp, CopyProof,
};
use crate::legacy_projects::IMPORT_BATCH;

use super::state::{self, encode, json_column, now, Totals};
use super::units::Key;
use super::unmanaged::{Kept, Removed};
use super::wire::Left;

struct Copy {
    row: i64,
    table: String,
    target: String,
    proof: CopyProof,
}

pub(super) fn remove_scope(path: &Path, id: &str, scope: Option<&Key>) -> rusqlite::Result<()> {
    let mut conn = state::work_writer(path)?;
    // Drop copied children first so the remaining authored evidence can
    // protect its parent from the cascade.
    for parent in [false, true] {
        loop {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let copies: Vec<Copy> = tx
                .prepare_cached(
                    "SELECT rowid,source_table,destination_key,app_move_copy FROM mc_import_origins
                  WHERE app_move_id=?1 AND (source_table IN ('memories','user_memories'))=?2
                    AND (?3 IS NULL OR (json_extract(app_move_copy,'$.previous_move') IS NULL
                                         AND json_extract(app_move_copy,'$.kind')=?3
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
                if let Some(earlier) = &copy.proof.previous_move {
                    // This move amended the row but never owned its creation.
                    // Keep the new baseline with the earlier owner.
                    tx.execute(
                        "UPDATE mc_import_origins SET app_move_id=?2,
                           app_move_copy=json_remove(app_move_copy,'$.previous_move','$.comparison')
                         WHERE rowid=?1",
                        params![copy.row, earlier],
                    )?;
                    continue;
                }
                // Vectors are derived. Removing a commit takes its vectors along;
                // their origins must still go, or a second move skips them.
                if matches!(
                    copy.table.as_str(),
                    "memory_embeddings" | "git_commit_embeddings"
                ) {
                    delete_destination(&tx, &copy.table, &copy.target)?;
                    tx.execute("DELETE FROM mc_import_origins WHERE rowid=?1", [copy.row])?;
                    continue;
                }
                let current = if copy.proof.stamp.is_some() {
                    destination_stamp(&tx, &copy.table, &copy.target)?
                } else {
                    None
                };
                let fields_changed = copy.proof.destination_fields.is_some()
                    && destination_fields(&tx, &copy.table, &copy.target)?
                        != copy.proof.destination_fields;
                if current != copy.proof.stamp
                    || fields_changed
                    || (parent && current.is_some() && has_authored_children(&tx, &copy.target)?)
                {
                    if scope.is_none() && current.is_some() {
                        kept.push(kept_kind(&tx, copy)?);
                    }
                    // Keeping even a missing destination's origin prevents
                    // an import from resurrecting a row the user deleted.
                    release(&tx, copy.row)?;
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

fn release(conn: &Connection, row: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE mc_import_origins SET app_move_id=NULL,app_move_copy=NULL WHERE rowid=?1",
        [row],
    )
}

pub(super) fn release_missing(path: &Path, id: &str) -> rusqlite::Result<usize> {
    let mut conn = state::work_writer(path)?;
    let mut cursor = 0;
    let mut released = 0;
    loop {
        // Inspect a batch without reserving the writer; then check again
        // under the write lock before changing any origins.
        let rows: Vec<(i64, String, String)> = conn.prepare_cached(
            "SELECT rowid,source_table,destination_key FROM mc_import_origins
              WHERE app_move_id=?1 AND rowid>?2 AND json_extract(app_move_copy,'$.stamp') IS NOT NULL
                AND json_extract(app_move_copy,'$.previous_move') IS NULL
              ORDER BY rowid LIMIT ?3",
        )?.query_map(params![id, cursor, IMPORT_BATCH as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let Some(last) = rows.last() else {
            return Ok(released);
        };
        cursor = last.0;
        let mut missing = Vec::new();
        for (row, table, key) in &rows {
            if !destination_exists(&conn, table, key)? {
                missing.push((row, table, key));
            }
        }
        if missing.is_empty() {
            continue;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (row, table, key) in missing {
            if !destination_exists(&tx, table, key)? {
                released += release(&tx, *row)?;
            }
        }
        tx.commit()?;
    }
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
    let mut conn = state::work_writer(path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    record_projects_in(&tx, id, result)?;
    tx.commit()
}

fn record_projects_in(conn: &Connection, id: &str, result: Removed) -> rusqlite::Result<()> {
    let mut record = state::load(conn, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    record.totals.removal_checked.extend(result.removed);
    for kept in result.kept {
        if record.totals.removal_checked.insert(kept.project_id) && kept.reason != "not_found" {
            tally(&mut record.totals, "project".into(), kept.reason);
        }
    }
    conn.execute(
        "UPDATE app_moves SET totals=?2,updated_at_ms=?3 WHERE move_id=?1",
        params![id, encode(&record.totals)?, now()],
    )?;
    Ok(())
}

pub(super) fn empty_projects(
    path: &Path,
    id: &str,
    batch: &[String],
) -> rusqlite::Result<Vec<String>> {
    let mut conn = state::work_writer(path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut empty = Vec::new();
    let mut kept = Vec::new();
    {
        let mut occupied = tx.prepare_cached(
            "SELECT
            EXISTS(SELECT 1 FROM memories WHERE level='project' AND owner_id=?1) OR
             EXISTS(SELECT 1 FROM notes WHERE project_path=?1) OR
             EXISTS(SELECT 1 FROM session_projects WHERE project_path=?1)",
        )?;
        for project in batch {
            if occupied.query_row([project], |r| r.get::<_, bool>(0))? {
                kept.push(Kept {
                    project_id: project.clone(),
                    reason: "changed_since".into(),
                });
            } else {
                empty.push(project.clone());
            }
        }
    }
    if !kept.is_empty() {
        record_projects_in(
            &tx,
            id,
            Removed {
                removed: Vec::new(),
                kept,
            },
        )?;
    }
    tx.commit()?;
    Ok(empty)
}

fn has_authored_children(conn: &Connection, target: &str) -> rusqlite::Result<bool> {
    // Verifications name files a person or mapping agent chose.
    // History records edits; clause evidence records the clauses the writer used.
    // Successor and conflict links record decisions that join multiple memories.
    // Embeddings are rebuilt by upkeep and are not evidence of any such decision.
    conn.prepare_cached("SELECT
        EXISTS(SELECT 1 FROM memory_verifications WHERE memory_id=CAST(?1 AS INTEGER)) OR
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
