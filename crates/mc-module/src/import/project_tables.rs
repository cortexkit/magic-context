//! Copy project-owned rows other than memories. The snapshot is attached as
//! `import_source`; `main` receives ordinary inserts so local triggers run.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};

use super::origins::{MoveOwner, SourceKey};
use super::project::{batches, local_id, BATCH_LIMIT};
use super::projects::NOTE_IN_USE;
use super::wire::{ProjectDone, ProjectParams};

#[derive(Clone, Copy)]
struct Table {
    name: &'static str,
    key: &'static str,
    columns: &'static str,
    rewritten: &'static [(&'static str, &'static str)],
    source_filter: &'static str,
    insert_filter: &'static str,
    /// The rows that the answer counts. All rows of `source_filter` are copied.
    counted: &'static str,
}

impl Table {
    const fn new(name: &'static str, key: &'static str, columns: &'static str) -> Self {
        Self {
            name,
            key,
            columns,
            rewritten: &[],
            source_filter: "1",
            insert_filter: "1",
            counted: "1",
        }
    }
}

const ID: &str = "CAST(id AS TEXT)";
const NOTES: Table = Table {
    source_filter: "type IS NOT 'session'",
    counted: NOTE_IN_USE,
    ..Table::new(
        "notes",
        ID,
        "type, status, content, surface_condition, created_at, updated_at, last_checked_at,
         ready_at, ready_reason, compiled_provider, compiled_config, compiled_at, compile_status,
         harness, compiled_check, manifest_json, check_hash, check_cron, check_version, check_status,
         check_failure_count, check_network_failure_count, check_quarantined_until, check_next_due_at,
         check_compiled_at, check_false_since_at, check_last_liveness_at, policy_version",
    )
};
const PRIMERS: Table = Table {
    insert_filter: "NOT EXISTS (SELECT 1 FROM main.primers AS p
                       WHERE p.project_path = ?1 AND p.question = s.question)",
    ..Table::new(
        "primers",
        ID,
        "question, question_embedding, question_embedding_model_id, answer, status, total_support,
         last_observed_at, answer_refreshed_at, source_candidate_ids, source_candidate_provenance,
         created_at, updated_at",
    )
};
const COMMITS: Table = Table::new(
    "git_commits",
    "json_array(project_path, sha)",
    "sha, short_sha, message, author, committed_at, indexed_at",
);
const VECTORS: Table = Table {
    // A prior origin prevents restoring a commit the user has since deleted.
    insert_filter: "EXISTS (SELECT 1 FROM main.git_commits AS c
                       WHERE c.project_path = ?1 AND c.sha = s.sha)",
    ..Table::new(
        "git_commit_embeddings",
        "json_array(project_path, sha, model_id)",
        "sha, embedding, model_id, created_at",
    )
};

// Match the bookkeeping entries of the COPIED list in legacy_projects/pool.rs.
// Keep existing derived rows because they describe the destination's current state.
const DERIVED_STATE: &[Table] = &[
    Table::new(
        "embedding_identity_active",
        "json_array(project_path, scope, model_id)",
        "scope, model_id, last_active_at",
    ),
    Table::new(
        "embedding_registrations",
        "project_path",
        "provider_identity, model_id, chunk_model_id, fingerprint, table_epoch, dims,
         provenance_json, generation, updated_at",
    ),
    Table {
        // A mark from one legacy key covers only that key's memory pool.
        rewritten: &[
            (
                "written_memory_id",
                "COALESCE((SELECT max(d.id)
               FROM temp.import_memory_sources AS m
               JOIN main.mc_import_origins AS o USING (namespace, source_table, source_key)
               JOIN main.memories AS d ON d.id = CAST(o.destination_key AS INTEGER)
              WHERE m.source_owner = s.project_path AND m.namespace = ?1
                AND m.source_table = 'memories' AND m.id <= s.written_memory_id), 0)",
            ),
            (
                "embedded_memory_id",
                "COALESCE((SELECT max(d.id)
               FROM temp.import_memory_sources AS m
               JOIN main.mc_import_origins AS o USING (namespace, source_table, source_key)
               JOIN main.memories AS d ON d.id = CAST(o.destination_key AS INTEGER)
              WHERE m.source_owner = s.project_path AND m.namespace = ?1
                AND m.source_table = 'memories' AND m.id <= s.embedded_memory_id), 0)",
            ),
        ],
        ..Table::new("memory_embedding_watermarks", "project_path", "updated_at")
    },
    Table::new(
        "project_key_files",
        "json_array(project_path, path)",
        "path, content, content_hash, local_token_estimate, generated_at, generated_by_model,
         generation_config_hash, stale_reason",
    ),
    Table::new("project_key_files_version", "project_path", "version"),
];

const BOOKKEEPING_HISTORY: &[Table] = &[
    Table {
        rewritten: &[("decision_key", "s.decision_key || '@' || ?1")],
        ..Table::new(
            "memory_journal",
            "decision_key",
            "operation, receipt_json, applied_at, before_json, after_json",
        )
    },
    Table::new(
        "retrospective_processed_windows",
        "json_array(project_path, window_key)",
        "window_key, processed_at",
    ),
];

#[derive(Debug, Default)]
pub(super) struct Counts {
    pub(super) copied: u64,
    pub(super) skipped: u64,
}

fn all() -> impl Iterator<Item = &'static Table> {
    const OWN: &[Table] = &[NOTES, PRIMERS, COMMITS, VECTORS];
    OWN.iter().chain(BOOKKEEPING_HISTORY).chain(DERIVED_STATE)
}

pub(super) fn destination_key(name: &str) -> Option<&'static str> {
    all()
        .find(|table| table.name == name)
        .map(|table| table.key)
}

#[cfg(test)]
pub(super) fn copied_tables() -> impl Iterator<Item = &'static str> {
    all().map(|table| table.name)
}

pub(super) fn copy(
    conn: &mut Connection,
    request: &ProjectParams,
    keys: &BTreeSet<String>,
    done: &mut ProjectDone,
    history: Counts,
    owner: Option<MoveOwner<'_>>,
) -> rusqlite::Result<()> {
    for (table, copied, skipped) in [
        (NOTES, &mut done.notes, &mut done.already_present.notes),
        (
            PRIMERS,
            &mut done.primers,
            &mut done.already_present.primers,
        ),
        (
            COMMITS,
            &mut done.commits,
            &mut done.already_present.commits,
        ),
    ] {
        let counts = copy_table(conn, table, request, keys, owner)?;
        *copied = counts.copied;
        *skipped = counts.skipped;
    }
    copy_table(conn, VECTORS, request, keys, owner)?;

    let mut bookkeeping = BTreeMap::from([("memory_history", (history.copied, history.skipped))]);
    for &table in BOOKKEEPING_HISTORY {
        let counts = copy_table(conn, table, request, keys, owner)?;
        bookkeeping.insert(table.name, (counts.copied, counts.skipped));
    }
    for &table in DERIVED_STATE {
        let counts = if decide(conn, table, request, owner)? {
            copy_table(conn, table, request, keys, owner)?
        } else {
            // A skipped table never enters a write batch; only count its rows
            // in the read-only snapshot for the import diagnostic.
            let mut query = conn.prepare_cached(&format!(
                "SELECT count(*) FROM import_source.{} WHERE project_path = ?1",
                table.name,
            ))?;
            let mut counts = Counts::default();
            for key in keys {
                counts.skipped += query.query_row([key], |r| r.get::<_, i64>(0))? as u64;
            }
            counts
        };
        bookkeeping.insert(table.name, (counts.copied, counts.skipped));
    }
    tracing::info!(project_id = %request.project_id, import_id = %request.import_id,
        copied_and_skipped = ?bookkeeping, "imported project bookkeeping");
    Ok(())
}

fn decide(
    conn: &mut Connection,
    table: Table,
    request: &ProjectParams,
    owner: Option<MoveOwner<'_>>,
) -> rusqlite::Result<bool> {
    if let Some(owner) = owner {
        // A restarted move may already have filled part of this table. Rows
        // from earlier imports or the project itself still take precedence.
        return conn
            .prepare_cached(&format!(
                "SELECT NOT EXISTS (
                SELECT 1 FROM (SELECT project_path, ({key}) AS copied_key FROM main.{name}) d
                 WHERE d.project_path=?1 AND NOT EXISTS (
                    SELECT 1 FROM mc_import_origins
                     WHERE namespace=?1 AND source_table=?2 AND app_move_id=?3
                       AND destination_key=d.copied_key))",
                name = table.name,
                key = table.key,
            ))?
            .query_row(params![request.project_id, table.name, owner.id], |r| {
                r.get(0)
            });
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let keys = params![request.project_id, table.name, request.import_id];
    let decision = tx
        .prepare_cached(
            "SELECT decision = 'copy' FROM mc_import_decisions
              WHERE namespace = ?1 AND table_name = ?2 AND import_id = ?3",
        )?
        .query_row(keys, |row| row.get::<_, bool>(0))
        .optional()?;
    let eligible = if let Some(decision) = decision {
        decision
    } else {
        tx.prepare_cached(&format!(
            "INSERT INTO mc_import_decisions (namespace, table_name, import_id, decision)
             VALUES (?1, ?2, ?3, CASE WHEN EXISTS (
                 SELECT 1 FROM main.{} WHERE project_path = ?1
             ) THEN 'skip' ELSE 'copy' END)
             RETURNING decision = 'copy'",
            table.name,
        ))?
        .query_row(keys, |row| row.get(0))?
    };
    tx.commit()?;
    Ok(eligible)
}

fn copy_table(
    conn: &mut Connection,
    table: Table,
    request: &ProjectParams,
    keys: &BTreeSet<String>,
    owner: Option<MoveOwner<'_>>,
) -> rusqlite::Result<Counts> {
    let Table {
        name,
        key,
        columns,
        rewritten,
        source_filter,
        insert_filter,
        counted,
    } = table;
    let (mut into, mut from) = (format!("project_path, {columns}"), format!("?1, {columns}"));
    for (column, value) in rewritten {
        into.push_str(", ");
        into.push_str(column);
        from.push_str(", ");
        from.push_str(value);
    }
    let select = format!(
        "SELECT rowid, {key}, ({counted}) IS TRUE FROM import_source.{name}
          WHERE project_path = ?1 AND rowid >= ?2 AND ({source_filter})
          ORDER BY rowid LIMIT ?3",
    );
    let insert = format!(
        "INSERT INTO main.{name} ({into})
         SELECT {from} FROM import_source.{name} AS s WHERE rowid = ?2 AND ({insert_filter})
         ON CONFLICT DO NOTHING RETURNING {key}",
    );
    let mut counts = Counts::default();
    // Visit each distinct legacy key in order. When several keys name the
    // same destination key, the first insert wins without updating live rows.
    for project_key in keys {
        batches(conn, |tx, after| {
            let rows: Vec<(i64, String, bool)> = tx
                .prepare_cached(&select)?
                .query_map(params![project_key, after, BATCH_LIMIT], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut statement = tx.prepare_cached(&insert)?;
            for (rowid, key, counted) in &rows {
                let counted = u64::from(*counted);
                let origin = SourceKey {
                    namespace: &request.project_id,
                    table: name,
                    key,
                };
                if let Some(old) = origin.find(tx)? {
                    if let Some(owner) = owner.filter(|_| matches!(name, "notes" | "primers")) {
                        super::reconcile::compare(tx, origin, owner, *rowid, &old)?;
                    }
                    if old.import_id == request.import_id {
                        counts.copied += counted;
                    } else {
                        counts.skipped += counted;
                    }
                } else if let Some(destination) = statement
                    .query_row(params![request.project_id, rowid], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()?
                {
                    if name == "memory_journal" {
                        remap_journal(tx, &destination, &request.project_id)?;
                    }
                    origin.record_copy(tx, &destination, &request.import_id, owner)?;
                    if let Some(owner) = owner.filter(|_| matches!(name, "notes" | "primers")) {
                        super::reconcile::copied(tx, origin, owner, *rowid)?;
                    }
                    counts.copied += counted;
                } else {
                    counts.skipped += counted;
                }
            }
            Ok(rows.last().and_then(|(id, ..)| id.checked_add(1)))
        })?;
    }
    Ok(counts)
}

fn map_json(
    text: Option<String>,
    rewrite: impl FnOnce(&mut Value) -> rusqlite::Result<()>,
) -> rusqlite::Result<Option<String>> {
    let Some(mut value) = text
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
    else {
        return Ok(text);
    };
    rewrite(&mut value)?;
    Ok(Some(value.to_string()))
}

fn map_id(tx: &Transaction<'_>, value: &mut Value) -> rusqlite::Result<()> {
    if let Some(old) = value.as_i64() {
        *value = json!(local_id(tx, old)?);
    }
    Ok(())
}

fn map_ids(tx: &Transaction<'_>, value: &mut Value) -> rusqlite::Result<()> {
    if let Some(ids) = value.as_array_mut() {
        for id in ids.iter_mut() {
            map_id(tx, id)?;
        }
        ids.retain(|id| !id.is_null());
    }
    Ok(())
}

fn map_snapshot(tx: &Transaction<'_>, snapshot: &mut Value) -> rusqlite::Result<()> {
    for field in ["id", "supersededByMemoryId"] {
        if let Some(id) = snapshot.get_mut(field) {
            map_id(tx, id)?;
        }
    }
    if let Some(merged) = snapshot.get_mut("mergedFrom") {
        if let Some(mut ids) = merged
            .as_str()
            .and_then(|text| serde_json::from_str(text).ok())
        {
            map_ids(tx, &mut ids)?;
            *merged = json!(ids.to_string());
        }
    }
    Ok(())
}

pub(super) fn remap_history(tx: &Transaction<'_>, id: &str) -> rusqlite::Result<()> {
    let (before, after, sources) = tx.prepare_cached(
        "SELECT before_json, after_json, source_ids_json FROM memory_history WHERE id = CAST(?1 AS INTEGER)",
    )?.query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let snapshot = |value: &mut Value| match value.get_mut("snapshot") {
        Some(snapshot) => map_snapshot(tx, snapshot),
        None => Ok(()),
    };
    tx.prepare_cached(
        "UPDATE memory_history SET before_json = ?2, after_json = ?3,
          source_ids_json = ?4 WHERE id = CAST(?1 AS INTEGER)",
    )?
    .execute(params![
        id,
        map_json(before, snapshot)?,
        map_json(after, snapshot)?,
        map_json(sources, |v| map_ids(tx, v))?,
    ])?;
    Ok(())
}

fn remap_journal(tx: &Transaction<'_>, key: &str, project: &str) -> rusqlite::Result<()> {
    let (before, after, receipt) = tx.prepare_cached(
        "SELECT before_json, after_json, receipt_json FROM memory_journal WHERE decision_key = ?1",
    )?.query_row([key], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let decision = |value: &mut Value| {
        if let Some(rows) = value.get_mut("rows").and_then(Value::as_array_mut) {
            for row in rows.iter_mut() {
                if let Some(id) = row.get_mut("memoryId") {
                    map_id(tx, id)?;
                }
                for field in ["before", "after"] {
                    if let Some(snapshot) = row.get_mut(field) {
                        map_snapshot(tx, snapshot)?;
                    }
                }
            }
            // Text for a row that was never copied has no local owner.
            rows.retain(|row| row["memoryId"].as_i64().is_some());
            value["decisionKey"] = json!(key);
            value["projectPath"] = json!(project);
        }
        map_receipt_ids(tx, value)
    };
    tx.prepare_cached(
        "UPDATE memory_journal SET before_json = ?2, after_json = ?3, receipt_json = ?4
          WHERE decision_key = ?1",
    )?
    .execute(params![
        key,
        map_json(before, decision)?,
        map_json(after, decision)?,
        map_json(receipt, |v| map_receipt_ids(tx, v))?,
    ])?;
    Ok(())
}

fn map_receipt_ids(tx: &Transaction<'_>, value: &mut Value) -> rusqlite::Result<()> {
    for field in ["memoryId", "survivorId"] {
        if let Some(id) = value.get_mut(field) {
            map_id(tx, id)?;
        }
    }
    for field in ["memoryIds", "sourceIds", "supersededIds"] {
        if let Some(ids) = value.get_mut(field) {
            map_ids(tx, ids)?;
        }
    }
    for field in ["revisions", "conflicts"] {
        if let Some(entries) = value.get_mut(field).and_then(Value::as_array_mut) {
            for entry in entries.iter_mut() {
                if let Some(id) = entry.get_mut("memoryId") {
                    map_id(tx, id)?;
                }
            }
            entries.retain(|entry| entry["memoryId"].as_i64().is_some());
        }
    }
    Ok(())
}
