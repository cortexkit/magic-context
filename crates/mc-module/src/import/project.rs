//! Copy project knowledge and shared user memories from a 0.49 store.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{
    params, Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::json;

use super::copies::{Copies, PreparedCopy};
use super::projects::MEMORY_IN_USE;
use super::wire::{ProjectCounts, ProjectDone, ProjectParams};
use super::{
    origins::{MoveOwner, SourceKey},
    project_tables,
    project_tables::Counts,
};
use crate::context_db::ContextDb;
use crate::legacy_projects::{key, memories, IMPORT_BATCH};

pub(super) const BATCH_LIMIT: i64 = IMPORT_BATCH as i64;

/// Copy the knowledge for `import.project`. Pass the operation's own
/// module store handle; its connection hosts the attached private snapshot,
/// which `copies` shares between the operations of an import.
pub async fn project(
    params: ProjectParams,
    old_store_path: &Path,
    module: Arc<ContextDb>,
    copies: &Copies,
) -> Result<ProjectDone, Refusal> {
    let old_store_path = old_store_path.to_owned();
    let copies = copies.clone();
    tokio::task::spawn_blocking(move || {
        project_blocking(&params, &old_store_path, &module, &copies, |folder| {
            key::with_git(folder, key::GIT_TIMEOUT)
        })
    })
    .await
    .map_err(internal)?
}

fn project_blocking(
    params: &ProjectParams,
    old_store_path: &Path,
    module: &ContextDb,
    copies: &Copies,
    git_key: impl Fn(&Path) -> Result<String, String>,
) -> Result<ProjectDone, Refusal> {
    let Some(snapshot) = copies
        .take(&params.import_id, old_store_path, module)
        .map_err(wire_refusal)?
    else {
        return Ok(empty_result());
    };
    // Folder keys and `old_projects` ids are both keys of the 0.49 store, so
    // a set merges them and copies a project named both ways only once.
    let mut keys = resolve_keys(&params.folders, git_key)?;
    keys.extend(params.old_projects.iter().cloned());
    module
        .with_connection(|conn| copy_selected(conn, &snapshot, params, &keys, None))
        .map_err(store_error)
}

fn empty_result() -> ProjectDone {
    ProjectDone {
        memories: 0,
        notes: 0,
        primers: 0,
        commits: 0,
        user_memories: 0,
        already_present: ProjectCounts::default(),
    }
}

/// Copy a single old key (or the person's memories) using the move's already
/// prepared store and its own writer. The same small copy batches still run.
pub(crate) fn copy_move_unit(
    conn: &mut Connection,
    snapshot: &PreparedCopy,
    project: &str,
    owner: MoveOwner<'_>,
) -> rusqlite::Result<()> {
    let keys = if owner.kind == "project" {
        BTreeSet::from([owner.source.to_owned()])
    } else {
        BTreeSet::new()
    };
    let params = ProjectParams {
        import_id: owner.id.to_owned(),
        project_id: project.to_owned(),
        folders: Vec::new(),
        old_projects: Vec::new(),
    };
    copy_selected(conn, snapshot, &params, &keys, Some(owner)).map(|_| ())
}

fn copy_selected(
    conn: &mut Connection,
    snapshot: &PreparedCopy,
    params: &ProjectParams,
    keys: &BTreeSet<String>,
    owner: Option<MoveOwner<'_>>,
) -> rusqlite::Result<ProjectDone> {
    let mut done = empty_result();
    with_snapshot(conn, snapshot, |conn| {
        select_sources(
            conn,
            &params.project_id,
            keys,
            owner.is_none_or(|o| o.kind == "person"),
        )?;
        copy_memories(conn, params, &mut done, owner)?;
        remap_references(conn, &params.import_id, owner)?;
        let history = copy_children(conn, &params.import_id, &params.project_id, owner)?;
        if !keys.is_empty() || owner.is_none() {
            project_tables::copy(conn, params, keys, &mut done, history, owner)?;
        }
        Ok(())
    })?;
    Ok(done)
}

fn resolve_keys(
    folders: &[String],
    git_key: impl Fn(&Path) -> Result<String, String>,
) -> Result<BTreeSet<String>, Refusal> {
    let mut keys = BTreeSet::new();
    for folder in folders.iter().collect::<BTreeSet<_>>() {
        let path = Path::new(folder);
        let unavailable = |reason: String| {
            Refusal::new(
                "folder_key_unavailable",
                "The folder has no legacy project key.",
                Some(json!({ "folder": folder, "reason": reason })),
            )
        };
        if !path.is_dir() {
            return Err(unavailable(
                "the path is not a folder on this machine".into(),
            ));
        }
        keys.insert(match key::without_git(path) {
            key::Probe::Known(key) => key,
            key::Probe::NeedsGit => git_key(path).map_err(unavailable)?,
        });
    }
    Ok(keys)
}

fn with_snapshot<T>(
    conn: &mut Connection,
    snapshot: &PreparedCopy,
    apply: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.execute(
        "ATTACH DATABASE ?1 AS import_source",
        [snapshot.read_only_uri()?],
    )?;
    let result = apply(conn);
    let clean = conn.execute_batch("DROP TABLE IF EXISTS temp.import_memory_sources;");
    let detach = conn.execute_batch("DETACH DATABASE import_source;");
    let value = result?;
    clean?;
    detach?;
    Ok(value)
}

fn wire_refusal(error: super::wire::Refusal) -> Refusal {
    match error {
        super::wire::Refusal::Busy { message, detail } => {
            Refusal::new("busy", &message, Some(json!(detail)))
        }
        super::wire::Refusal::StoreUnavailable { message, detail } => {
            Refusal::new("store_unavailable", &message, Some(json!(detail)))
        }
        other => internal(format_args!("unexpected snapshot refusal: {other:?}")),
    }
}

fn store_error(error: rusqlite::Error) -> Refusal {
    if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) {
        Refusal::new(
            "busy",
            "The import store is busy.",
            Some(json!({
                "retry_after_ms": super::service::RETRY_AFTER_MS
            })),
        )
    } else {
        internal(error)
    }
}

fn internal(error: impl std::fmt::Display) -> Refusal {
    tracing::error!(%error, "could not import project memories");
    Refusal::new("internal", "Could not import project memories.", None)
}

fn select_sources(
    conn: &Connection,
    project: &str,
    keys: &BTreeSet<String>,
    include_person: bool,
) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE import_memory_sources (
            id INTEGER PRIMARY KEY, source_owner TEXT NOT NULL, namespace TEXT NOT NULL,
            source_table TEXT NOT NULL, source_key TEXT NOT NULL
         );",
    )?;
    // Migration preserves project ids but allocates fresh snapshot ids for
    // user memories. Only their original ids have meaning across snapshots.
    conn.execute(
        "INSERT INTO temp.import_memory_sources
         SELECT id, owner_id, ?1, 'memories', CAST(id AS TEXT)
           FROM import_source.memories
          WHERE level = 'project' AND owner_id IN (SELECT value FROM json_each(?2))
         UNION ALL
         SELECT id, owner_id, 'user', 'user_memories', CAST(user_id AS TEXT)
           FROM (SELECT id, owner_id, CASE WHEN json_valid(metadata_json)
                          THEN json_extract(metadata_json, '$.user_memory_id') END AS user_id
                   FROM import_source.memories WHERE level = 'global' AND owner_id = 'self')
           WHERE ?3 AND typeof(user_id) = 'integer'",
        params![project, json!(keys).to_string(), include_person],
    )?;
    Ok(())
}

struct MemorySource {
    id: i64,
    owner: String,
    namespace: String,
    table: String,
    key: String,
    in_use: bool,
}

impl MemorySource {
    fn origin(&self) -> SourceKey<'_> {
        SourceKey {
            namespace: &self.namespace,
            table: &self.table,
            key: &self.key,
        }
    }
}

fn copy_memories(
    conn: &mut Connection,
    params: &ProjectParams,
    done: &mut ProjectDone,
    owner: Option<MoveOwner<'_>>,
) -> rusqlite::Result<()> {
    let table = memories::ImportMemoryTable::load(conn)?;
    let now = crate::memory_writes::now_ms();
    let select = format!(
        "SELECT s.id, source_owner, namespace, source_table, source_key, ({MEMORY_IN_USE}) IS TRUE
           FROM temp.import_memory_sources AS s JOIN import_source.memories AS m USING (id)
          WHERE s.id > ?2 ORDER BY s.id LIMIT ?3"
    );
    let mut own = BTreeMap::new();
    batches(conn, |tx, after| {
        let rows: Vec<MemorySource> = tx
            .prepare_cached(&select)?
            .query_map(params![now, after, BATCH_LIMIT], |row| {
                Ok(MemorySource {
                    id: row.get(0)?,
                    owner: row.get(1)?,
                    namespace: row.get(2)?,
                    table: row.get(3)?,
                    key: row.get(4)?,
                    in_use: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        for row in &rows {
            let (level, to, copied, skipped) = if row.table == "user_memories" {
                (
                    "global",
                    "self",
                    &mut done.user_memories,
                    &mut done.already_present.user_memories,
                )
            } else {
                (
                    "project",
                    params.project_id.as_str(),
                    &mut done.memories,
                    &mut done.already_present.memories,
                )
            };
            let counted = u64::from(row.in_use);
            match row.origin().find(tx)? {
                Some(origin) if origin.import_id != params.import_id => {
                    if let Some(owner) = owner {
                        super::reconcile::compare(tx, row.origin(), owner, row.id, &origin)?;
                    }
                    *skipped += counted;
                }
                Some(_) => *copied += counted,
                None => {
                    let own = match own.entry((level, row.owner.clone())) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(own_before_copy(tx, row, level, to)?)
                        }
                    };
                    let copy = table.copy(tx, row.id, &row.owner, to, own, now)?;
                    row.origin()
                        .record_copy(tx, &copy.to_string(), &params.import_id, owner)?;
                    if let Some(owner) = owner {
                        super::reconcile::copied(tx, row.origin(), owner, row.id)?;
                    }
                    *copied += counted;
                }
            }
        }
        Ok(rows.last().map(|row| row.id))
    })
}

fn own_before_copy(
    tx: &Transaction<'_>,
    source: &MemorySource,
    level: &str,
    to: &str,
) -> rusqlite::Result<memories::Own> {
    // Like the mover's Own, this includes archived destination rows for
    // review, but excludes copies from this source pool regardless of when
    // their origins were recorded. Only live rows can be duplicates.
    let mut statement = tx.prepare_cached(
        "SELECT category, normalized_hash, content FROM main.memories AS m
         WHERE level = ?1 AND owner_id = ?2 AND id NOT IN (
            SELECT CAST(o.destination_key AS INTEGER) FROM mc_import_origins AS o
              JOIN temp.import_memory_sources AS s USING (namespace, source_table, source_key)
             WHERE o.namespace = ?3 AND o.source_table = ?4 AND s.source_owner = ?5
         ) ORDER BY id",
    )?;
    let mut rows = statement.query(params![
        level,
        to,
        source.namespace,
        source.table,
        source.owner
    ])?;
    let mut own = memories::Own::default();
    while let Some(row) = rows.next()? {
        own.include(row.get(0)?, row.get(1)?, &row.get::<_, String>(2)?);
    }
    Ok(own)
}

pub(super) fn batches(
    conn: &mut Connection,
    mut batch: impl FnMut(&Transaction<'_>, i64) -> rusqlite::Result<Option<i64>>,
) -> rusqlite::Result<()> {
    let mut after = i64::MIN;
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next = batch(&tx, after)?;
        tx.commit()?;
        match next {
            Some(id) => after = id,
            None => return Ok(()),
        }
    }
}

pub(super) fn local_id(tx: &Transaction<'_>, source: i64) -> rusqlite::Result<Option<i64>> {
    let key = tx.prepare_cached(
        "SELECT namespace, source_table, source_key FROM temp.import_memory_sources WHERE id = ?1"
    )?.query_row([source], |row| Ok((
        row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
    ))).optional()?;
    let Some((namespace, table, key)) = key else {
        return Ok(None);
    };
    let origin = SourceKey {
        namespace: &namespace,
        table: &table,
        key: &key,
    }
    .find(tx)?;
    let Some(origin) = origin else {
        return Ok(None);
    };
    tx.prepare_cached("SELECT id FROM main.memories WHERE id = CAST(?1 AS INTEGER)")?
        .query_row([origin.destination_key], |row| row.get(0))
        .optional()
}

struct References {
    id: i64,
    copy: i64,
    superseded_by: Option<i64>,
    overrides: Option<i64>,
    overrides_revision: Option<i64>,
    merged_from: Option<String>,
    local_merged_from: Option<String>,
}

fn remap_references(
    conn: &mut Connection,
    import_id: &str,
    owner: Option<MoveOwner<'_>>,
) -> rusqlite::Result<()> {
    // All copies now have origins, including later source ids. A retry of an
    // interrupted request can finish the pointers without copying rows again.
    batches(conn, |tx, after| {
        let rows: Vec<References> = tx
            .prepare_cached(
                "SELECT s.id, d.id, old.superseded_by_memory_id, old.overrides_memory_id,
                    old.overrides_revision, old.merged_from, d.merged_from
               FROM temp.import_memory_sources AS s
               JOIN mc_import_origins USING (namespace, source_table, source_key)
               JOIN import_source.memories AS old ON old.id = s.id
               JOIN main.memories AS d ON d.id = CAST(destination_key AS INTEGER)
              WHERE s.id > ?1 AND import_id = ?2 AND app_move_id IS ?4
                AND (old.superseded_by_memory_id IS NOT NULL OR old.overrides_memory_id IS NOT NULL
                     OR old.merged_from IS NOT NULL)
              ORDER BY s.id LIMIT ?3",
            )?
            .query_map(
                params![after, import_id, BATCH_LIMIT, owner.map(|o| o.id)],
                |row| {
                    Ok(References {
                        id: row.get(0)?,
                        copy: row.get(1)?,
                        superseded_by: row.get(2)?,
                        overrides: row.get(3)?,
                        overrides_revision: row.get(4)?,
                        merged_from: row.get(5)?,
                        local_merged_from: row.get(6)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        for row in &rows {
            let resolve = |id: Option<i64>| {
                id.map(|id| local_id(tx, id))
                    .transpose()
                    .map(Option::flatten)
            };
            let superseded_by = resolve(row.superseded_by)?;
            let overrides = resolve(row.overrides)?;
            let mut merged = memories::merged_ids(row.local_merged_from.as_deref());
            let before = merged.len();
            for source in memories::merged_ids(row.merged_from.as_deref()) {
                merged.extend(local_id(tx, source)?);
            }
            let merged_from = (merged.len() > before).then(|| json!(merged).to_string());
            // A collision already points at the live survivor, and that
            // pointer takes precedence over any relationship in the snapshot.
            tx.prepare_cached(
                "UPDATE memories SET
                    superseded_by_memory_id = COALESCE(superseded_by_memory_id, ?1),
                    overrides_revision = CASE WHEN overrides_memory_id IS NULL AND ?2 IS NOT NULL
                                              THEN ?3 ELSE overrides_revision END,
                    overrides_memory_id = COALESCE(overrides_memory_id, ?2),
                    merged_from = COALESCE(?4, merged_from)
                  WHERE id = ?5 AND ((superseded_by_memory_id IS NULL AND ?1 IS NOT NULL)
                     OR (overrides_memory_id IS NULL AND ?2 IS NOT NULL) OR ?4 IS NOT NULL)",
            )?
            .execute(params![
                superseded_by,
                overrides,
                row.overrides_revision,
                merged_from,
                row.copy
            ])?;
        }
        Ok(rows.last().map(|row| row.id))
    })
}

struct Child {
    table: &'static str,
    parent: &'static str,
    other_parent: Option<&'static str>,
    source_key: &'static str,
    insert: &'static str,
}

const CHILDREN: &[Child] = &[
    Child {
        table: "memory_history", parent: "memory_id", other_parent: None,
        source_key: "CAST(c.id AS TEXT)",
        insert: "INSERT INTO memory_history
                   (memory_id, revision, previous_text, applied_at, reason, evidence_json,
                    source_ids_json, decision_key, after_text, before_json, after_json)
                 SELECT ?1, revision, previous_text, applied_at, reason, evidence_json,
                         source_ids_json, decision_key || '@' || ?2, after_text, before_json, after_json
                    FROM import_source.memory_history WHERE rowid = ?3
                   ON CONFLICT(memory_id, revision) DO NOTHING RETURNING CAST(id AS TEXT)",
    },
    Child {
        table: "memory_clause_evidence", parent: "memory_id", other_parent: None,
        source_key: "json_array(c.memory_id, c.revision, c.clause_ordinal)",
        insert: "INSERT INTO memory_clause_evidence
                    (memory_id, revision, clause_ordinal, text_hash, evidence_json)
                 SELECT ?1, revision, clause_ordinal, text_hash, evidence_json
                   FROM import_source.memory_clause_evidence WHERE rowid = ?3
                 RETURNING json_array(memory_id, revision, clause_ordinal)",
    },
    Child {
        table: "memory_embeddings", parent: "memory_id", other_parent: None,
        source_key: "json_array(c.memory_id, c.model_id)",
        insert: "INSERT INTO memory_embeddings (memory_id, model_id, embedding)
                  SELECT ?1, e.model_id, e.embedding FROM import_source.memory_embeddings AS e
                    JOIN import_source.memories AS old ON old.id = e.memory_id
                    JOIN main.memories AS local ON local.id = ?1 AND local.content = old.content
                   WHERE e.rowid = ?3
                  ON CONFLICT(memory_id, model_id) DO NOTHING
                 RETURNING json_array(memory_id, model_id)",
    },
    Child {
        table: "memory_verifications", parent: "memory_id", other_parent: None,
        source_key: "json_array(c.memory_id, c.file_path)", insert: "",
    },
    Child {
        table: "memory_successor_links", parent: "source_id", other_parent: Some("successor_id"),
        source_key: "json_array(c.source_id, c.successor_id)",
        insert: "INSERT INTO memory_successor_links (source_id, successor_id, decision_key)
                 SELECT ?1, ?2, decision_key FROM import_source.memory_successor_links WHERE rowid = ?3
                 ON CONFLICT(source_id, successor_id) DO NOTHING RETURNING json_array(source_id, successor_id)",
    },
    Child {
        table: "memory_conflict_links", parent: "left_id", other_parent: Some("right_id"),
        source_key: "json_array(c.left_id, c.right_id)",
        insert: "INSERT INTO memory_conflict_links (left_id, right_id, decision_key)
                 SELECT min(?1, ?2), max(?1, ?2), decision_key
                   FROM import_source.memory_conflict_links WHERE rowid = ?3
                 ON CONFLICT(left_id, right_id) DO NOTHING RETURNING json_array(left_id, right_id)",
    },
];

pub(super) fn child_destination_key(table: &str) -> Option<&'static str> {
    CHILDREN
        .iter()
        .find(|child| child.table == table)
        .map(|child| child.source_key)
}

#[cfg(test)]
pub(super) fn child_tables() -> impl Iterator<Item = &'static str> {
    CHILDREN.iter().map(|child| child.table)
}

struct ChildSource {
    rowid: i64,
    namespace: String,
    key: String,
    parent: i64,
    other_parent: Option<i64>,
}

const SKIPPED_HISTORY: &str = "skipped";

fn copy_children(
    conn: &mut Connection,
    import_id: &str,
    project: &str,
    owner: Option<MoveOwner<'_>>,
) -> rusqlite::Result<Counts> {
    let mut history = Counts::default();
    for child in CHILDREN {
        let verification = child.table == "memory_verifications";
        let is_history = child.table == "memory_history";
        let (other, second_join) = child.other_parent.map_or_else(
            || ("NULL", String::new()),
            |other| {
                (
                    "r.target",
                    format!(
                        "JOIN copies AS r ON r.source = c.{other} AND r.namespace = l.namespace"
                    ),
                )
            },
        );
        let parent = if verification {
            "l.verification_target"
        } else {
            "l.target"
        };
        // Verifications of a live source archived on collision go to its
        // survivor. The snapshot's archived rows keep their own verifications.
        let query = format!(
            "WITH copies AS NOT MATERIALIZED (
                 SELECT s.id AS source, s.namespace, m.id AS target,
                         CASE WHEN ?3 IS NULL AND m.status = 'archived' AND
                                  (old.status IS NULL OR old.status IN ('active', 'permanent'))
                             THEN COALESCE(survivor.id, m.id) ELSE m.id END AS verification_target
                   FROM temp.import_memory_sources AS s
                   JOIN mc_import_origins USING (namespace, source_table, source_key)
                   JOIN main.memories AS m ON m.id = CAST(destination_key AS INTEGER)
                   JOIN import_source.memories AS old ON old.id = s.id
                    LEFT JOIN main.memories AS survivor ON survivor.id = m.superseded_by_memory_id
                    WHERE ?3 IS NULL OR (app_move_id = ?3 AND json_extract(app_move_copy,'$.previous_move') IS NULL)
             )
             SELECT c.rowid, l.namespace, {source_key}, {parent}, {other}
               FROM import_source.{table} AS c
               JOIN copies AS l ON l.source = c.{source_parent} {second_join}
              WHERE c.rowid > ?1 ORDER BY c.rowid LIMIT ?2",
            source_key = child.source_key,
            table = child.table,
            source_parent = child.parent,
        );
        batches(conn, |tx, after| {
            let rows: Vec<ChildSource> = tx
                .prepare_cached(&query)?
                .query_map(params![after, BATCH_LIMIT, owner.map(|o| o.id)], |row| {
                    Ok(ChildSource {
                        rowid: row.get(0)?,
                        namespace: row.get(1)?,
                        key: row.get(2)?,
                        parent: row.get(3)?,
                        other_parent: row.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            for row in &rows {
                let origin = SourceKey {
                    table: child.table,
                    key: &row.key,
                    namespace: &row.namespace,
                };
                if let Some(recorded) = origin.find(tx)? {
                    if is_history {
                        if recorded.destination_key == SKIPPED_HISTORY
                            || recorded.import_id != import_id
                        {
                            history.skipped += 1;
                        } else {
                            history.copied += 1;
                        }
                    }
                    continue;
                }
                let destination = if verification {
                    Some(memories::import_verification(tx, row.parent, row.rowid)?)
                } else {
                    let extra: &dyn rusqlite::ToSql = match child.table {
                        "memory_history" => &project,
                        _ => &row.other_parent,
                    };
                    tx.prepare_cached(child.insert)?
                        .query_row(params![row.parent, extra, row.rowid], |row| {
                            row.get::<_, String>(0)
                        })
                        .optional()?
                };
                if let Some(destination) = destination {
                    if is_history {
                        project_tables::remap_history(tx, &destination)?;
                        history.copied += 1;
                    }
                    origin.record_copy(tx, &destination, import_id, owner)?;
                } else if is_history {
                    // The local revision already describes a different write. Record the skip,
                    // not the local row's id: the source edit was never copied or attributed to it.
                    origin.record_copy(tx, SKIPPED_HISTORY, import_id, owner)?;
                    history.skipped += 1;
                }
            }
            Ok(rows.last().map(|row| row.rowid))
        })?;
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY: &str = include_str!("../../testdata/context-schema.sql");

    fn legacy(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&LEGACY.replace(":applied_at", "0"))
            .unwrap();
        conn
    }

    fn request(folder: &Path) -> ProjectParams {
        ProjectParams {
            project_id: "pj-project".into(),
            import_id: "first".into(),
            folders: vec![folder.display().to_string()],
            old_projects: Vec::new(),
        }
    }

    #[test]
    fn reimport_keeps_local_history_and_copies_notes_after_a_history_collision() {
        use crate::memory_writes::{self as mw, person};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let old = legacy(&path);
        old.execute_batch(
            "INSERT INTO memories(id,project_path,category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at) VALUES
              (1,'legacy','CONSTRAINTS','Original rule','original',1,1,1,1)",
        )
        .unwrap();
        let module = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        let import = |name: &str| {
            project_blocking(
                &ProjectParams {
                    project_id: "pj-project".into(),
                    import_id: name.into(),
                    folders: vec![],
                    old_projects: vec!["legacy".into()],
                },
                &path,
                &module,
                &Copies::default(),
                |_| unreachable!(),
            )
            .unwrap()
        };
        assert_eq!(import("first").memories, 1);
        module.with_connection(|db| {
            let memory = mw::get_memory(db, 1).unwrap().unwrap();
            person::edit(
                db,
                &person::OwnerRef {
                    level: "project".into(),
                    owner_id: "pj-project".into(),
                },
                person::Target {
                    id: memory.id,
                    revision: memory.revision,
                },
                &person::Edit {
                    content: Some("Local correction".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        });
        let history = || {
            module.with_connection(|db| {
            db.query_row(
                "SELECT json_group_array(json_array(id,revision,previous_text,after_text,decision_key,before_json,after_json))
                   FROM memory_history WHERE memory_id = 1", [], |row| row.get::<_, String>(0),
            ).unwrap()
        })
        };
        let original_history = history();
        old.execute_batch(
            "INSERT INTO memory_history(memory_id,revision,previous_text,after_text,applied_at,reason,evidence_json,source_ids_json,decision_key)
               SELECT id,revision,content,'Legacy correction',2,'edit','[]','[]','legacy-edit' FROM memories;
             UPDATE memories SET content='Legacy correction', normalized_hash='legacy-edit', revision=revision+1;
             INSERT INTO notes(type,project_path,content,created_at,updated_at)
               VALUES ('project','legacy','New project note',2,2);",
        ).unwrap();

        let second = import("second");
        assert_eq!(
            (
                second.memories,
                second.already_present.memories,
                second.notes
            ),
            (0, 1, 1)
        );
        assert_eq!(history(), original_history);
        module.with_connection(|db| {
            assert_eq!(
                mw::get_memory(db, 1).unwrap().unwrap().content,
                "Local correction"
            );
            assert_eq!(
                db.query_row("SELECT content FROM notes", [], |row| row
                    .get::<_, String>(0))
                    .unwrap(),
                "New project note"
            );
            db.execute_batch(
                "CREATE TRIGGER no_history_retry BEFORE INSERT ON memory_history
              BEGIN SELECT RAISE(ABORT, 'skipped legacy history must not be tried again'); END;",
            )
            .unwrap();
        });
        let third = import("third");
        assert_eq!(
            (third.already_present.memories, third.already_present.notes),
            (1, 1)
        );
        assert_eq!(history(), original_history);
    }

    fn purge_imported_journal(legacy_keys: bool) {
        use crate::memory_writes as mw;
        use mw::person::*;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let old = legacy(&path);
        old.execute_batch("INSERT INTO memories(id,project_path,category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at,status) VALUES
              (1,'legacy','CONSTRAINTS','Text to remove','one',1,1,1,1,'active'),
              (2,'legacy','CONSTRAINTS','Text to keep','two',1,1,1,1,'active');
            INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key)
              VALUES (1,0,'',1,'write','[]','[1,2]','k1'), (2,0,'',1,'write','[]','[1,2]','k1');").unwrap();
        let decision = |label: &str| {
            json!({
            "decisionKey": "k1", "sourceIds": [1, 2], "survivorId": 2,
            "rows": [
                {"memoryId": 1, "before": null, "after": {"id": 1, "content": "Text to remove", "revision": 1}},
                {"memoryId": 2, "before": null, "after": {"id": 2, "content": label, "revision": 1}},
            ],
        }).to_string()
        };
        let before = decision("Text to keep before");
        let after = decision("Text to keep after");
        old.execute("INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,before_json,after_json)
            VALUES ('legacy','k1','write','{\"memoryId\":2}',1,?1,?2)", params![before, after]).unwrap();
        let module = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        module.with_connection(|db| {
            db.execute_batch("INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES
                (1,'project','pj-project','swe:architecture','ARCHITECTURE','Unrelated local row','local',1,1,1,1)").unwrap();
        });
        let request = ProjectParams {
            project_id: "pj-project".into(),
            import_id: "first".into(),
            folders: vec![],
            old_projects: vec!["legacy".into()],
        };
        assert_eq!(
            project_blocking(
                &request,
                &path,
                &module,
                &Copies::default(),
                |_| unreachable!()
            )
            .unwrap()
            .memories,
            2
        );
        module.with_connection(|db| {
            let owner = OwnerRef { level: "project".into(), owner_id: request.project_id };
            if legacy_keys {
                db.execute("UPDATE memory_history SET decision_key='k1' WHERE memory_id IN (2,3)", []).unwrap();
                db.execute("UPDATE memory_journal SET before_json=?1,after_json=?2 WHERE decision_key='k1@pj-project'", params![before, after]).unwrap();
            } else {
                let ids: (i64, i64, i64) = db.query_row("SELECT json_extract(j.before_json,'$.rows[0].memoryId'),
                    json_extract(j.after_json,'$.rows[0].after.id'), json_extract(j.receipt_json,'$.memoryId')
                    FROM memory_history h JOIN memory_journal j USING (decision_key) WHERE h.memory_id=2",
                    [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
                assert_eq!(ids, (2, 2, 3));
            }
            let targets = [DeleteTarget::from(&mw::get_memory(db, 2).unwrap().unwrap())];
            let approved = Approval::approved_by_operator_confirm(&owner, "req", &targets);
            delete(db, &owner, &targets, approved, "req").unwrap();
            assert!(mw::get_memory(db, 2).unwrap().is_none());
            assert_eq!(mw::get_memory(db, 1).unwrap().unwrap().content, "Unrelated local row");
            assert_eq!(mw::get_memory(db, 3).unwrap().unwrap().content, "Text to keep");
            let (before,after): (String,String) = db.query_row("SELECT before_json,after_json FROM memory_journal
                WHERE decision_key='k1@pj-project'", [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
            assert!(!before.contains("Text to remove") && !after.contains("Text to remove"));
            assert!(before.contains("Text to keep before") && after.contains("Text to keep after"));
        });
    }

    #[test]
    fn confirmed_delete_scrubs_only_the_deleted_row_in_an_imported_decision() {
        purge_imported_journal(false);
    }

    #[test]
    fn confirmed_delete_follows_origins_to_a_journal_imported_with_old_keys() {
        purge_imported_journal(true);
    }

    fn with_imported_decision(check: impl FnOnce(&Connection)) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let old = legacy(&path);
        old.execute_batch("INSERT INTO memories(id,project_path,category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at,status) VALUES
              (1,'legacy','CONSTRAINTS','Project rule','one',1,1,1,1,'active'),
              (2,'another-project','CONSTRAINTS','Private to the other project','two',1,1,1,1,'active');
            INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key,
              before_json,after_json) VALUES
              (1,0,'',1,'write','[]','[1,2]','shared-decision',
                '{\"version\":1,\"snapshot\":{\"id\":1,\"supersededByMemoryId\":2}}',
                '{\"version\":1,\"snapshot\":{\"id\":1,\"mergedFrom\":\"[1,2]\"}}');").unwrap();
        let decision = json!({
            "decisionKey": "shared-decision", "sourceIds": [1, 2], "survivorId": 1,
            "rows": [
                {"memoryId": 1, "before": null, "after": {"id": 1, "content": "Project rule"}},
                {"memoryId": 2, "before": {"id": 2, "content": "Private to the other project"}, "after": null},
            ],
        }).to_string();
        old.execute("INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,before_json,after_json)
            VALUES ('legacy','shared-decision','write','{\"supersededIds\":[1,2],\"revisions\":[{\"memoryId\":1,\"revision\":1},{\"memoryId\":2,\"revision\":1}]}',1,?1,?1)", [decision]).unwrap();
        let module = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        module.with_connection(|db| {
            db.execute_batch("INSERT INTO memories(id,level,owner_id,category,origin_category,content,
                normalized_hash,first_seen_at,created_at,updated_at,last_seen_at) VALUES
                (1,'project','pj-project','swe:architecture','ARCHITECTURE','Unrelated local rule','local',1,1,1,1)").unwrap();
        });
        let request = ProjectParams {
            project_id: "pj-project".into(),
            import_id: "first".into(),
            folders: vec![],
            old_projects: vec!["legacy".into()],
        };
        assert_eq!(
            project_blocking(
                &request,
                &path,
                &module,
                &Copies::default(),
                |_| unreachable!()
            )
            .unwrap()
            .memories,
            1
        );
        module.with_connection(|db| check(db));
    }

    #[test]
    fn import_keeps_only_copied_memories_in_both_journal_snapshots() {
        with_imported_decision(|db| {
            let (before, after): (String, String) = db.query_row(
                "SELECT before_json, after_json FROM memory_journal WHERE decision_key = 'shared-decision@pj-project'",
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            for snapshot in [before, after] {
                assert!(
                    !snapshot.contains("Private to the other project"),
                    "an uncopied row left text in the journal"
                );
                let decision: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
                assert_eq!(
                    decision["rows"],
                    json!([
                        {"memoryId": 2, "before": null, "after": {"id": 2, "content": "Project rule"}}
                    ])
                );
            }
        });
    }

    #[test]
    fn import_maps_history_source_ids_to_the_copied_memories() {
        with_imported_decision(|db| {
            let sources: String = db
                .query_row(
                    "SELECT source_ids_json FROM memory_history WHERE memory_id = 2",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&sources).unwrap(),
                json!([2])
            );
        });
    }

    #[test]
    fn import_maps_snapshot_and_receipt_references_without_reusing_foreign_ids() {
        with_imported_decision(|db| {
            let (before, after): (String, String) = db
                .query_row(
                    "SELECT before_json, after_json FROM memory_history WHERE memory_id = 2",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
            let before = parse(&before);
            let after = parse(&after);
            assert_eq!(
                before["snapshot"],
                json!({"id": 2, "supersededByMemoryId": null})
            );
            assert_eq!(after["snapshot"], json!({"id": 2, "mergedFrom": "[2]"}));
            let (decision, receipt): (String, String) = db.query_row(
                "SELECT after_json, receipt_json FROM memory_journal WHERE decision_key = 'shared-decision@pj-project'",
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            let decision = parse(&decision);
            assert_eq!(decision["sourceIds"], json!([2]));
            assert_eq!(decision["survivorId"], json!(2));
            let receipt = parse(&receipt);
            assert_eq!(receipt["supersededIds"], json!([2]));
            assert_eq!(
                receipt["revisions"],
                json!([{"memoryId": 2, "revision": 1}])
            );
        });
    }

    fn reimport_vectors(local_vector: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let old = legacy(&path);
        old.execute_batch(
            "INSERT INTO memories(id,project_path,category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at) VALUES
              (1,'legacy','CONSTRAINTS','Use cache','cache',1,1,1,1),
              (2,'legacy','CONSTRAINTS','Leave alone','alone',1,1,1,1)",
        )
        .unwrap();
        let module = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        let import = |name: &str| {
            let request = ProjectParams {
                project_id: "pj-project".into(),
                import_id: name.into(),
                folders: vec![],
                old_projects: vec!["legacy".into()],
            };
            project_blocking(
                &request,
                &path,
                &module,
                &Copies::default(),
                |_| unreachable!(),
            )
        };
        import("first").unwrap();
        module.with_connection(|db| {
            let tx = db.transaction().unwrap();
            crate::memory_writes::update_content(&tx, 1, "Use disk", "disk").unwrap();
            if local_vector {
                tx.execute(
                    "INSERT INTO memory_embeddings VALUES (2,x'000000000000803f','model')",
                    [],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        });
        old.execute_batch(
            "INSERT INTO memory_embeddings VALUES
              (1,x'0000803f00000000','model'), (2,x'0000803f00000000','model');
            INSERT INTO notes(type,status,content,harness,project_path,created_at,updated_at)
            VALUES ('smart','active','New note','pi','legacy',2,2);",
        )
        .unwrap();
        assert_eq!(import("second").unwrap().notes, 1);
        import("third").unwrap();
        module.with_connection(|db| {
            let vectors = db
                .prepare(
                    "SELECT memory_id, hex(embedding) FROM memory_embeddings ORDER BY memory_id",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            let expected = if local_vector {
                "000000000000803F"
            } else {
                "0000803F00000000"
            };
            assert_eq!(vectors, [(2, expected.to_owned())]);
        });
    }

    #[test]
    fn reimport_keeps_the_local_vector_and_copies_new_notes() {
        reimport_vectors(true);
    }

    #[test]
    fn reimport_copies_vectors_only_for_unchanged_text() {
        reimport_vectors(false);
    }

    #[test]
    fn import_normalizes_missing_status_and_older_imports_can_still_be_archived() {
        use crate::memory_writes as mw;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let old = legacy(&path);
        old.execute_batch(
            "INSERT INTO memories(id,project_path,category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at,status) VALUES
              (1,'legacy','CONSTRAINTS','Old rule','one',1,1,1,1,NULL),
              (2,'legacy','CONSTRAINTS','Ordinary rule','two',1,1,1,1,'active')",
        )
        .unwrap();
        let module = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        let request = ProjectParams {
            project_id: "pj-project".into(),
            import_id: "first".into(),
            folders: vec![],
            old_projects: vec!["legacy".into()],
        };
        project_blocking(
            &request,
            &path,
            &module,
            &Copies::default(),
            |_| unreachable!(),
        )
        .unwrap();
        let writer = mw::Writer {
            harness: "pi",
            session: "chat",
            project: "pj-project",
            authority: None,
            line: None,
        };
        let reader = mc_db::memory_profile::visibility::Reader::for_session(None);
        module.with_connection(|db| {
            let imported = db.query_row("SELECT status FROM memories WHERE id=1", [], |r| r.get::<_, Option<String>>(0)).unwrap();
            // The second row stands in for a row from an older import.
            db.execute("UPDATE memories SET status = NULL WHERE id=2", []).unwrap();
            let memory = mw::get_agent_memory(db, 2, &reader).unwrap().unwrap();
            assert!(memory.is_mutable());
            mw::mutate_in(mw::immediate(db).unwrap(), &writer, &mw::Change {
                operation: mw::Operation::Archive, targets: &[(2,memory.revision)],
                content: None, category: None, reason: None,
            }, Some(&reader)).unwrap();
            let previous: String = db.query_row("SELECT json_extract(before_json, '$.snapshot.status') FROM memory_history WHERE memory_id=2", [], |r| r.get(0)).unwrap();
            assert_eq!(previous, "active");
            assert_eq!(imported.as_deref(), Some("active"));
        });
    }

    #[test]
    fn git_timeout_refuses_all_rows_and_subfolders_share_the_checkout_key() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("checkout");
        crate::legacy_projects::golden_repository(&repo);
        let old_path = dir.path().join("context.db");
        let old = legacy(&old_path);
        old.execute(
            "INSERT INTO memories (project_path, category, content, normalized_hash,
                                   first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, 'CONSTRAINTS', 'from git', 'hash', 1, 1, 1, 1)",
            [format!(
                "git:{}",
                crate::legacy_projects::GOLDEN_ROOT_COMMIT
            )],
        )
        .unwrap();
        old.execute(
            "INSERT INTO user_memories (content, promoted_at, created_at, updated_at)
                       VALUES ('user entry', 1, 1, 1)",
            [],
        )
        .unwrap();
        let db = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        let params = request(&repo);
        // Inject a timeout at the git boundary so the test isn't at the mercy
        // of a host command's speed or the process-wide PATH.
        let failed = project_blocking(&params, &old_path, &db, &Copies::default(), |folder| {
            assert_eq!(folder, repo);
            Err("git did not finish within 5000 ms".into())
        })
        .unwrap_err();
        assert_eq!(failed.code, "folder_key_unavailable");
        assert_eq!(
            db.with_connection(|conn| conn
                .query_row("SELECT count(*) FROM memories", [], |row| row
                    .get::<_, i64>(0)))
                .unwrap(),
            0
        );
        let params = ProjectParams {
            folders: vec![
                repo.display().to_string(),
                repo.join("sub").display().to_string(),
            ],
            ..params
        };
        let done = project_blocking(&params, &old_path, &db, &Copies::default(), |folder| {
            key::with_git(folder, key::GIT_TIMEOUT)
        })
        .unwrap();
        assert_eq!((done.memories, done.user_memories), (1, 1));
    }

    #[test]
    fn chat_retirement_keeps_project_and_user_origins() {
        use crate::retire::delete::{delete_session, Target};

        let dir = tempfile::tempdir().unwrap();
        let old_path = dir.path().join("context.db");
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let old = legacy(&old_path);
        old.execute(
            "INSERT INTO memories (project_path, category, content, normalized_hash, source_session_id,
                                   first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, 'CONSTRAINTS', 'from chat', 'hash', 'chat-id', 1, 1, 1, 1)",
            [key::directory_key(&folder)],
        ).unwrap();
        old.execute(
            "INSERT INTO user_memories (content, promoted_at, created_at, updated_at)
                       VALUES ('user entry', 1, 1, 1)",
            [],
        )
        .unwrap();
        let db = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        let mut params = request(&folder);
        project_blocking(&params, &old_path, &db, &Copies::default(), |_| {
            unreachable!("outside git")
        })
        .unwrap();
        db.with_connection(|conn| {
            delete_session(
                conn,
                Target {
                    session: "chat-id",
                    agent: "agent-id",
                },
            )
        })
        .unwrap();
        params.import_id = "after-retirement".into();
        let retired = project_blocking(&params, &old_path, &db, &Copies::default(), |_| {
            unreachable!("outside git")
        })
        .unwrap();
        assert_eq!(
            (
                retired.memories,
                retired.user_memories,
                retired.already_present.memories,
                retired.already_present.user_memories
            ),
            (0, 0, 1, 1)
        );

        db.with_connection(|conn| conn.execute("DELETE FROM memories WHERE level = 'project'", []))
            .unwrap();
        params.import_id = "after-user-deletion".into();
        let deleted = project_blocking(&params, &old_path, &db, &Copies::default(), |_| {
            unreachable!("outside git")
        })
        .unwrap();
        assert_eq!((deleted.memories, deleted.already_present.memories), (0, 1));
    }

    #[cfg(feature = "memory-replica")]
    #[tokio::test]
    async fn user_duplicate_of_replica_arrived_memory_archives_under_that_survivor() {
        use crate::replica::{hub::InMemoryHub, test_support::Computer};

        let hub = InMemoryHub::new();
        let sender = Computer::new(&hub, 1);
        let receiver = Computer::new(&hub, 2);
        let content = "Use UTC in logs.";
        sender.db.with_connection(|conn| conn.execute(
            "INSERT INTO memories(level, owner_id, category, origin_category, content, normalized_hash,
                                  first_seen_at, created_at, updated_at, last_seen_at, status)
             VALUES ('global', 'self', 'mc:user-unsorted', 'USER_MEMORY', ?1, ?2, 1, 1, 1, 1, 'active')",
            params![content, crate::memory_writes::normalized_hash(content)],
        )).unwrap();
        sender.sync().await;
        receiver.sync().await;
        assert_eq!(receiver.live(), [content]);
        let survivor: i64 = receiver.value("SELECT id FROM memories WHERE global_id IS NOT NULL");

        let dir = tempfile::tempdir().unwrap();
        let old_path = dir.path().join("context.db");
        let old = legacy(&old_path);
        old.execute(
            "INSERT INTO user_memories (content, promoted_at, created_at, updated_at) VALUES (?1, 1, 1, 1)",
            [content],
        ).unwrap();
        let mut params = request(dir.path());
        let first = project(
            params.clone(),
            &old_path,
            receiver.db.clone(),
            &Copies::default(),
        )
        .await
        .unwrap();
        assert_eq!(first.user_memories, 1);
        assert_eq!(receiver.live(), [content]);
        assert_eq!(receiver.value::<i64>("SELECT superseded_by_memory_id FROM memories WHERE status = 'archived' AND global_id IS NULL"), survivor);
        assert_eq!(receiver.value::<i64>("SELECT count(*) FROM replica_outbox AS o JOIN memories AS m ON m.id = o.local_id WHERE o.kind = 'memory' AND o.change = 'create' AND m.status = 'archived'"), 1);
        params.import_id = "repeat".into();
        let repeat = project(params, &old_path, receiver.db.clone(), &Copies::default())
            .await
            .unwrap();
        assert_eq!(
            (repeat.user_memories, repeat.already_present.user_memories),
            (0, 1)
        );
        assert_eq!(receiver.value::<i64>("SELECT count(*) FROM memories"), 2);
    }
}
