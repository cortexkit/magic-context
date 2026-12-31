//! Plain SQLite notes, written in the same transaction as the local edit.

use std::time::{Duration, Instant};

use rusqlite::{params, Connection, Transaction};

use crate::context_migrations::replica_schema::{
    any_changed, row_role, shared_metadata, Child, Table, CAPTURING, CHILDREN, MEMORIES, NOW_MS,
    TABLES,
};

mod body;
mod settle;
#[cfg(feature = "test-support")]
pub mod test_support;
#[cfg(test)]
mod tests;

pub use body::{build_body, may_leave, placed_project, ProjectEligibility};
pub(crate) use body::{export_audience, may_export};

/// A project containing only this person's own chats stays on this computer.
/// The presence of its mark matters, not the value used by the writer.
pub fn project_held(conn: &Connection, project: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM context_store_meta WHERE key = ?1)")?
        .query_row([format!("{LOCAL_PROJECT_MARK}{project}")], |row| row.get(0))
}

pub const LOCAL_PROJECT_MARK: &str = "ck_mc_local_project:";
pub use settle::settle;
pub(crate) use settle::{
    advance_notes, has_notes, read_notes, settle_with_policy, take_notes, Settled,
};

pub(crate) const BATCH_ROWS: usize = 200;

pub(crate) struct BatchBudget {
    start: Instant,
    time: Duration,
    #[cfg(test)]
    rows: Option<usize>,
}

impl BatchBudget {
    pub(crate) fn start() -> Self {
        Self::at(Instant::now())
    }

    pub(crate) fn at(start: Instant) -> Self {
        Self {
            start,
            time: Duration::from_millis(40),
            #[cfg(test)]
            rows: None,
        }
    }

    pub(crate) fn with_time(mut self, time: Duration) -> Self {
        self.time = time;
        self
    }

    pub(crate) fn with_deadline(mut self, start: Instant, time: Duration) -> Self {
        self.start = start;
        self.with_time(time)
    }

    #[cfg(test)]
    pub(crate) fn with_rows(mut self, rows: Option<usize>) -> Self {
        self.rows = rows;
        self
    }

    pub(crate) fn full(&self, rows: usize) -> bool {
        #[cfg(test)]
        if let Some(limit) = self.rows {
            return rows >= limit;
        }
        // Leave time for fact derivation and history, which need to see the
        // whole chunk. Even on a slow disk, let at least one row make progress.
        rows >= BATCH_ROWS || (rows > 0 && self.start.elapsed() >= self.time)
    }
}

/// Start capturing edits. Migration alone must not enable capture.
pub fn install(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    for sql in capture_sql() {
        tx.execute_batch(&sql)?;
    }
    Ok(())
}

fn capture_sql() -> impl Iterator<Item = String> {
    TABLES
        .iter()
        .map(|table| table_triggers(table))
        .chain(CHILDREN.iter().map(child_triggers))
}

pub(crate) fn capture_matches(conn: &Connection) -> rusqlite::Result<bool> {
    let mut statement =
        conn.prepare_cached("SELECT sql FROM sqlite_schema WHERE type='trigger' AND name=?1")?;
    for sql in capture_sql() {
        // The generator emits a CREATE statement per trigger. SQLite keeps
        // its body verbatim but drops the final statement separator.
        for definition in sql.split("CREATE TRIGGER ").skip(1) {
            let name = definition
                .split_ascii_whitespace()
                .next()
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let stored: Option<String> = rusqlite::OptionalExtension::optional(
                statement.query_row([name], |row| row.get(0)),
            )?;
            if stored
                .as_deref()
                .and_then(|sql| sql.strip_prefix("CREATE TRIGGER "))
                != Some(definition.trim_end().trim_end_matches(';'))
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Stop capturing edits without discarding already committed notes.
pub fn remove(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    for name in TABLES
        .iter()
        .map(|t| t.name)
        .chain(CHILDREN.iter().map(|c| c.name))
    {
        for suffix in ["ai", "au", "ad"] {
            tx.execute_batch(&format!("DROP TRIGGER IF EXISTS {name}_shared_{suffix};"))?;
        }
    }
    Ok(())
}

/// Query the transaction's schema, so change-over and rollback take effect
/// even for another process that has already opened the database.
pub fn installed(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                       WHERE type = 'trigger' AND name = 'memories_shared_ai')",
    )?
    .query_row([], |row| row.get(0))
}

/// Agent tools use the same writer table as leased runs. Before shared
/// capture is installed, naming the tool would change the original outbox's
/// actor, so leave those transactions unnamed.
pub fn name_agent(tx: &Transaction<'_>) -> rusqlite::Result<bool> {
    let active = installed(tx)?;
    if active {
        crate::replica_writer::name_writer(tx, "agent", None, &[])?;
    }
    Ok(active)
}

/// Clear the transactional writer identity before committing an agent edit.
pub fn commit_agent(tx: Transaction<'_>, named: bool) -> rusqlite::Result<()> {
    if named {
        crate::replica_writer::unname_writer(&tx)?;
    }
    tx.commit()
}

/// A reviewed removal is scoped to its roster, unlike an ordinary DELETE.
/// Record it before the caller purges with capture suppressed by `replica_applying`.
pub fn note_removal(
    tx: &Transaction<'_>,
    table: &Table,
    local_id: i64,
    computers: &[String],
) -> rusqlite::Result<()> {
    if installed(tx)? {
        let computers = serde_json::to_string(computers)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let sql = format!("INSERT INTO shared_changes(global_id, row_kind, local_id, revision, change, computers, noted_at)
            SELECT global_id, '{}', id, revision, 'remove', ?2, {NOW_MS} FROM {} WHERE id = ?1", table.kind, table.name);
        tx.prepare_cached(&sql)?
            .execute(params![local_id, computers])?;
        if table.kind == MEMORIES.kind {
            let global: String = tx
                .prepare_cached("SELECT global_id FROM memories WHERE id = ?1")?
                .query_row([local_id], |r| r.get(0))?;
            crate::shared_store::hide_target(tx, local_id, &global)?;
        }
    }
    Ok(())
}

fn note(table: &Table, row: &str, change: &str, person: &str, from: &str) -> String {
    let role = row_role(table, row);
    format!(
        "INSERT INTO shared_changes
             (global_id, row_kind, local_id, revision, change, actor, run_id, lease_created, lease_number, noted_at)
         SELECT {row}.global_id, '{kind}', {row}.id, {row}.revision, {change},
                CASE WHEN {person} THEN 'person' ELSE (SELECT actor FROM replica_writer LIMIT 1) END,
                (SELECT run_id FROM replica_writer LIMIT 1),
                CASE WHEN EXISTS (SELECT 1 FROM replica_writer WHERE role = {role}) THEN
                    COALESCE((SELECT json_extract(CAST(body AS TEXT), '$.created')
                      FROM shared_state WHERE singleton = 1), 0) END,
                (SELECT epoch FROM replica_writer WHERE role = {role}), {NOW_MS}
           {from};",
        kind = table.kind,
    )
}

fn table_triggers(table: &Table) -> String {
    let name = table.name;
    let memory = table.kind == MEMORIES.kind;
    let person = if memory {
        "NEW.source_type = 'person'"
    } else {
        "0"
    };
    let moved = match table.kind {
        "memory" => "NEW.level IS NOT OLD.level OR NEW.owner_id IS NOT OLD.owner_id",
        "primer" => "NEW.project_path IS NOT OLD.project_path",
        _ => "0",
    };
    let note_at = |change, person| {
        note(
            table,
            "m",
            change,
            person,
            &format!("FROM {name} m WHERE m.id = NEW.id"),
        )
    };
    let person_revision = "(NEW.revision >> 16) > (OLD.revision >> 16)";
    // When shared capture is enabled, preexisting rows have ids. Also assign one on update for
    // an old, previously unaddressable row that first receives an edit here.
    let assign = format!(
        "UPDATE {name} SET global_id = 'r.' || lower(hex(randomblob(16)))
                           WHERE id = NEW.id AND global_id IS NULL;"
    );
    let identify = |guard| {
        format!(
            "INSERT OR IGNORE INTO replica_ids(kind, global_id, local_id)
                           SELECT '{}', global_id, id FROM {name} WHERE id = NEW.id {guard};",
            table.kind
        )
    };
    let clear_derived = if memory {
        "DELETE FROM replica_derived WHERE local_id = NEW.id
           AND (NEW.status IS NOT OLD.status
             OR NEW.superseded_by_memory_id IS NOT OLD.superseded_by_memory_id);
         DELETE FROM replica_pending_links WHERE kind = 'memory' AND local_id = NEW.id AND (
           (field = 'superseded_by_memory_id' AND NEW.superseded_by_memory_id IS NOT OLD.superseded_by_memory_id)
           OR (field = 'overrides_memory_id' AND NEW.overrides_memory_id IS NOT OLD.overrides_memory_id));"
    } else {
        ""
    };
    let delete_derived = if memory {
        "DELETE FROM replica_derived WHERE local_id = OLD.id;"
    } else {
        ""
    };
    let changed = if memory {
        let columns = table
            .replicated
            .iter()
            .copied()
            .filter(|column| *column != "metadata_json")
            .collect::<Vec<_>>();
        // Adding a local key to absent metadata must not turn it into a
        // shareable edit just because SQLite then stores an empty object.
        format!(
            "{} OR NULLIF({}, '{{}}') IS NOT NULLIF({}, '{{}}')",
            any_changed(&columns),
            shared_metadata("NEW.metadata_json"),
            shared_metadata("OLD.metadata_json")
        )
    } else {
        any_changed(table.replicated)
    };
    format!(
        "CREATE TRIGGER {name}_shared_ai AFTER INSERT ON {name} WHEN {CAPTURING} BEGIN
             {assign}
             {identify_insert}
             {insert}
         END;
         CREATE TRIGGER {name}_shared_au AFTER UPDATE OF revision, {columns} ON {name}
           WHEN {CAPTURING} AND ({person_revision} OR ({changed})) BEGIN
             {assign}
             {identify_update}
             {update}
             {clear_derived}
         END;
         CREATE TRIGGER {name}_shared_ad AFTER DELETE ON {name}
           WHEN {CAPTURING} AND OLD.global_id IS NOT NULL BEGIN
             {delete}
             {delete_derived}
         END;",
        identify_insert = identify(""),
        identify_update = identify("AND OLD.global_id IS NULL"),
        columns = table.replicated.join(", "),
        insert = note_at("'insert'", person),
        update = note_at(
            &format!("CASE WHEN {moved} THEN 'move' ELSE 'update' END"),
            person_revision
        ),
        delete = note(table, "OLD", "'delete'", "0", ""),
    )
}

fn child_triggers(child: &Child) -> String {
    let name = child.name;
    let owner = |row: &str| {
        if name == "memory_conflict_links" {
            // Local row ids can be in opposite orders on different computers.
            format!(
                "(SELECT id FROM memories WHERE id IN ({row}.left_id, {row}.right_id)
                      ORDER BY global_id LIMIT 1)"
            )
        } else {
            format!("{row}.{}", child.owner)
        }
    };
    let old = owner("OLD");
    let new = owner("NEW");
    let parents = |row: &str| {
        if name == "memory_conflict_links" {
            format!("{row}.left_id, {row}.right_id")
        } else {
            format!("{row}.{}", child.owner)
        }
    };
    // During conversion a child edit can arrive before its old parent's id
    // has been assigned. Capture the writer now, not whoever later converts
    // the parent's body. For a conflict both ids are needed to choose its owner.
    let identify = |parents: &str| {
        format!(
            "UPDATE memories SET global_id = 'r.' || lower(hex(randomblob(16)))
                              WHERE id IN ({parents}) AND global_id IS NULL;
         INSERT OR IGNORE INTO replica_ids(kind, global_id, local_id)
             SELECT 'memory', global_id, id FROM memories WHERE id IN ({parents});"
        )
    };
    let link = |id: &str, condition: &str| {
        note(
            &MEMORIES,
            "m",
            "'link'",
            "0",
            &format!("FROM memories m WHERE m.id = {id} AND m.global_id IS NOT NULL {condition}"),
        )
    };
    format!(
        "CREATE TRIGGER {name}_shared_ai AFTER INSERT ON {name} WHEN {CAPTURING} BEGIN
              {identify_new}
             {added}
         END;
         CREATE TRIGGER {name}_shared_au AFTER UPDATE ON {name}
           WHEN {CAPTURING} AND ({changed}) BEGIN
              {identify_both}
             {left}
             {added}
         END;
         CREATE TRIGGER {name}_shared_ad AFTER DELETE ON {name} WHEN {CAPTURING} BEGIN
              {identify_old}
             {removed}
         END;",
        changed = any_changed(child.replicated),
        identify_new = identify(&parents("NEW")),
        identify_old = identify(&parents("OLD")),
        identify_both = identify(&format!("{}, {}", parents("OLD"), parents("NEW"))),
        added = link(&new, ""),
        left = link(&old, &format!("AND {old} IS NOT {new}")),
        removed = link(&old, ""),
    )
}
