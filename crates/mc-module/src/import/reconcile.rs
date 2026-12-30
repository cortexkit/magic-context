//! Compare a later offline snapshot with both sides of an earlier copy.

use rusqlite::{params, OptionalExtension, Transaction};

use super::origins::{
    decode_proof, destination_fields, destination_stamp, stamp, MoveOwner, Origin, SourceKey,
};
use crate::memory_writes::{self, person};

pub(super) fn copied(
    tx: &Transaction<'_>,
    key: SourceKey<'_>,
    owner: MoveOwner<'_>,
    row: i64,
) -> rusqlite::Result<()> {
    let origin = key.find(tx)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let mut proof = decode_proof(
        origin
            .proof
            .as_deref()
            .ok_or(rusqlite::Error::InvalidQuery)?,
    )?;
    proof.source_stamp = source_stamp(tx, key.table, row)?;
    proof.destination_fields = destination_fields(tx, key.table, &origin.destination_key)?;
    key.save_proof(tx, owner.id, &proof)
}

fn source_stamp(tx: &Transaction<'_>, table: &str, row: i64) -> rusqlite::Result<Option<String>> {
    // The converted user memory can have a synthetic revision, and older
    // archive writers did not all advance it. Include the authored fields.
    let sql = match table {
        "memories" | "user_memories" => {
            "SELECT revision,content,status,category,importance,expires_at
               FROM import_source.memories WHERE id=CAST(?1 AS INTEGER)"
        }
        // Upgrading each copy of context.db can assign new replica identities.
        "notes" => {
            "SELECT type,status,content,surface_condition,created_at,updated_at
                      FROM import_source.notes WHERE id=CAST(?1 AS INTEGER)"
        }
        "primers" => {
            "SELECT question,answer,status,total_support,last_observed_at,
                        answer_refreshed_at,created_at,updated_at
                      FROM import_source.primers WHERE id=CAST(?1 AS INTEGER)"
        }
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    stamp(tx, sql, &row.to_string())
}

pub(super) fn compare(
    tx: &Transaction<'_>,
    key: SourceKey<'_>,
    owner: MoveOwner<'_>,
    row: i64,
    origin: &Origin,
) -> rusqlite::Result<()> {
    let (Some(prior), Some(proof)) = (&origin.app_move_id, &origin.proof) else {
        // An ordinary import never gives a move authority to edit its copies.
        return Ok(());
    };
    let mut proof = decode_proof(proof)?;
    let replayed_amendment = prior == owner.id && proof.previous_move.is_some();
    if prior == owner.id && !replayed_amendment {
        return Ok(());
    }
    let Some(terminal_at) = tx
        .prepare_cached(
            "SELECT coalesce(json_extract(totals,'$.checked_at_ms'),created_at_ms)
           FROM app_moves WHERE move_id=?1 AND state='switched'",
        )?
        .query_row(
            [proof
                .previous_move
                .as_ref()
                .filter(|_| replayed_amendment)
                .unwrap_or(prior)],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    let target = &origin.destination_key;
    let current = destination_fields(tx, key.table, target)?;
    let unchanged = current.is_some()
        && if proof.destination_fields.is_some() {
            current == proof.destination_fields
        } else {
            destination_stamp(tx, key.table, target)? == proof.stamp
        };
    let old_stamp = source_stamp(tx, key.table, row)?;
    let source_changed = if let Some(baseline) = &proof.source_stamp {
        old_stamp.as_ref() != Some(baseline)
    } else {
        legacy_changed(
            tx,
            key.table,
            row,
            target,
            unchanged,
            terminal_at,
            proof.stamp.as_deref(),
        )?
    };
    let result = match (source_changed, unchanged) {
        (false, true) => "brought",
        (false, false) => "moved_before",
        (true, false) => "changed_in_both",
        (true, true) if amend(tx, key, row, target)? => {
            if !replayed_amendment {
                proof.previous_move = Some(prior.clone());
            }
            proof.source_stamp = old_stamp;
            proof.stamp = destination_stamp(tx, key.table, target)?;
            proof.destination_fields = destination_fields(tx, key.table, target)?;
            proof.comparison = None;
            return key.save_proof(tx, owner.id, &proof);
        }
        (true, true) => "already_there",
    };
    if unchanged && !source_changed && proof.source_stamp.is_none() {
        proof.source_stamp = old_stamp;
        proof.destination_fields = current;
    }
    proof.comparison = Some((owner.id.into(), result.into()));
    key.save_proof(tx, prior, &proof)
}

fn legacy_changed(
    tx: &Transaction<'_>,
    table: &str,
    row: i64,
    target: &str,
    unchanged: bool,
    terminal_at: i64,
    receipt_stamp: Option<&str>,
) -> rusqlite::Result<bool> {
    let (table, fields) = match table {
        "memories" | "user_memories" => {
            ("memories", "content,status,category,importance,expires_at")
        }
        "notes" => ("notes", "type,status,content,surface_condition"),
        "primers" => ("primers", "question,answer,status"),
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    if table == "memories" {
        let revision = stamp(
            tx,
            "SELECT revision FROM import_source.memories WHERE id=CAST(?1 AS INTEGER)",
            &row.to_string(),
        )?;
        if revision.as_deref() != receipt_stamp {
            return Ok(true);
        }
    }
    if unchanged {
        // The destination is still a usable baseline when the receipt itself
        // predates source stamps. Do not compare installation-specific fields.
        let old = stamp(
            tx,
            &format!("SELECT {fields} FROM import_source.{table} WHERE id=CAST(?1 AS INTEGER)"),
            &row.to_string(),
        )?;
        let local = stamp(
            tx,
            &format!("SELECT {fields} FROM main.{table} WHERE id=CAST(?1 AS INTEGER)"),
            target,
        )?;
        return Ok(old != local);
    }
    // An edited or missing destination cannot tell us the old text. Only a
    // source write after the earlier move is evidence in that case.
    tx.prepare_cached(&format!(
        "SELECT coalesce(updated_at, 0) > ?2 FROM import_source.{table} WHERE id=?1",
    ))?
    .query_row(params![row, terminal_at], |r| r.get(0))
}

fn amend(
    tx: &Transaction<'_>,
    key: SourceKey<'_>,
    row: i64,
    target: &str,
) -> rusqlite::Result<bool> {
    let id = target.parse().map_err(|_| rusqlite::Error::InvalidQuery)?;
    match key.table {
        "memories" | "user_memories" => memory(tx, row, id),
        "notes" => tx.prepare_cached(
            "UPDATE main.notes SET (type,status,content,surface_condition,updated_at) =
                 (SELECT type,status,content,surface_condition,?3 FROM import_source.notes WHERE id=?2)
               WHERE id=?1",
        )?.execute(params![id, row, memory_writes::now_ms()]).map(|n| n == 1),
        "primers" => tx.prepare_cached(
            "UPDATE main.primers SET
                 (question,answer,status,total_support,last_observed_at,answer_refreshed_at,updated_at) =
                  (SELECT question,answer,status,total_support,last_observed_at,answer_refreshed_at,?3
                     FROM import_source.primers WHERE id=?2),
                 question_embedding = CASE WHEN question IS (SELECT question FROM import_source.primers WHERE id=?2) THEN question_embedding END,
                 question_embedding_model_id = CASE WHEN question IS (SELECT question FROM import_source.primers WHERE id=?2) THEN question_embedding_model_id END
               WHERE id=?1 AND NOT EXISTS (
                 SELECT 1 FROM main.primers p WHERE p.id<>?1 AND p.project_path=main.primers.project_path
                   AND p.question=(SELECT question FROM import_source.primers WHERE id=?2))",
        )?.execute(params![id, row, memory_writes::now_ms()]).map(|n| n == 1),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn memory(tx: &Transaction<'_>, row: i64, id: i64) -> rusqlite::Result<bool> {
    let (content, category, tag, status, importance, expires_at) = tx.prepare_cached(
        "SELECT content,category,origin_category,coalesce(status,'active'),importance,expires_at
           FROM import_source.memories WHERE id=?1",
    )?.query_row([row], |r| Ok((
        r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
        r.get::<_, String>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, Option<i64>>(5)?,
    )))?;
    let memory = memory_writes::get_memory(tx, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let owner = person::OwnerRef {
        level: memory.level,
        owner_id: memory.owner_id,
    };
    let target = person::Target {
        id,
        revision: memory.revision,
    };
    let edit = person::Edit {
        content: Some(content),
        category: Some((category, tag)),
        importance,
    };
    match person::edit_imported_in(tx, &owner, target, &edit, (&status, expires_at)) {
        Ok(_) => Ok(true),
        Err(person::PersonError::Duplicate | person::PersonError::Stale) => Ok(false),
        Err(error) => Err(rusqlite::Error::ToSqlConversionFailure(
            format!("offline memory correction: {error:?}").into(),
        )),
    }
}
