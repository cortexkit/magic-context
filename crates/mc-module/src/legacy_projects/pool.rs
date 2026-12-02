//! One legacy key's pool of project rows, moved to the one project that
//! claims its folder, or copied to every project that does, in bounded
//! batches ([`BATCH`]), each in its own transaction.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::types::Value;
use rusqlite::{params, Connection, TransactionBehavior};

use super::memories;
use super::pace::{self, Transaction, Work};
use super::store::{self, Row, Table};
use crate::replica::join_status::Kind;

/// Rows changed per table.
pub(crate) type Rows = BTreeMap<String, u64>;

/// What became of a pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Rows changed, per project they went to.
    Done(BTreeMap<String, Rows>),
    /// Nothing was left to move: the pool was moved or copied before.
    Nothing,
    /// The pool was left as it is.
    Held(Held),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Held {
    /// The keys and their project belong to different workspaces, and a
    /// project can be in only one. The 0.49 merge refused these too.
    Workspaces(BTreeSet<i64>),
}

/// Tables a contested key's rows are copied from: knowledge about the
/// project, which each project the folder belongs to should have. The
/// embedding bookkeeping goes with the copied memory vectors, so each
/// project's copies count as embedded; a commit's copy takes the commit's
/// vectors along for the same reason. Notes are copied only when they are
/// not a session's own.
const COPIED: &[&str] = &[
    "embedding_identity_active",
    "embedding_registrations",
    "git_commits",
    "memory_embedding_watermarks",
    "memory_journal",
    "notes",
    "primers",
    "project_key_files",
    "project_key_files_version",
    "retrospective_processed_windows",
];

/// Moved from a contested key to its first target by id and never copied: a
/// session's project mapping. A session belongs to one project, so its row
/// goes where the key's original rows go (to the first target, as a commit's
/// original row does), and
/// a read of a project's sessions (the dreamer's reflect task, which reads
/// the stored events of the project's sessions) still finds it.
const FIRST_ONLY: &[&str] = &["session_projects"];

/// Left under a contested key: one session's state and caches (a session
/// ran in one folder, and no row says which project's folder that was),
/// per-project caches each project builds for itself, workspace membership
/// (a project is in one workspace, under a unique display name). The copy
/// leaves every table outside [`COPIED`] and [`FIRST_ONLY`]; this list names
/// the ones sorted on purpose, and a test fails when a table is in no list.
#[cfg(test)]
pub(super) const LEFT: &[&str] = &[
    "compartment_chunk_embeddings",
    "domain_mutation_epoch",
    "embedding_measurement_corpus",
    "git_sweep_coordinator",
    "memory_activity_ledger",
    "memory_agent_fragments",
    "memory_applied_rows",
    "memory_applied_snapshots",
    "memory_classification_items",
    "memory_decision_receipts",
    "memory_observations",
    "memory_pending_facts",
    "memory_publications",
    "memory_stage_attempts",
    "memory_tool_proposals",
    "mural_manifest",
    "primer_candidates",
    "project_state",
    "rescore_jobs",
    "shadow_embedding_registrations",
    "synapse_batch_ledger",
    "workspace_members",
];

/// The tables a contested key's rows are copied from, and the ones moved to
/// its first target only.
#[cfg(test)]
pub(super) fn contested_tables() -> Vec<&'static str> {
    COPIED.iter().chain(FIRST_ONLY).copied().collect()
}

/// Which of a table's rows count as knowledge: a session's own notes don't.
fn knowledge_filter(table: &str) -> &'static str {
    if table == "notes" {
        "type IS NOT 'session'"
    } else {
        "1"
    }
}

fn workspaces(conn: &Connection, keys: &BTreeSet<&str>) -> rusqlite::Result<BTreeSet<i64>> {
    if !store::table_exists(conn, "workspace_members")? {
        return Ok(BTreeSet::new());
    }
    conn.prepare(
        "SELECT DISTINCT workspace_id FROM workspace_members
          WHERE project_path IN (SELECT value FROM json_each(?1))",
    )?
    .query_map(
        [serde_json::to_string(keys).expect("keys serialize")],
        |row| row.get(0),
    )?
    .collect()
}

/// After a batch of rows reaches a project: the 0.49 merge's alias record
/// for the old key (`v22_identity_rekey_map`, which workspace reads follow)
/// when the key goes to one project, and a fresh git sweep for each
/// project. Every batch writes both, so a pool cut short by a restart still
/// has them; a batch that finds nothing left writes neither.
fn after_rows(
    conn: &Connection,
    from: &str,
    single: Option<&str>,
    targets: &[&str],
    now: i64,
) -> rusqlite::Result<()> {
    if let Some(to) = single {
        if store::table_exists(conn, "v22_identity_rekey_map")? {
            conn.execute(
                "INSERT INTO v22_identity_rekey_map (old_project_path, new_project_path, rekeyed_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(old_project_path) DO UPDATE SET
                     new_project_path = excluded.new_project_path,
                     rekeyed_at = excluded.rekeyed_at",
                params![from, to, now],
            )?;
        }
    }
    if store::table_exists(conn, "git_sweep_coordinator")? {
        for to in targets {
            conn.execute(
                "UPDATE git_sweep_coordinator
                    SET lease_holder = NULL, lease_expires_at = NULL, last_swept_at = NULL
                  WHERE project_path = ?1",
                [to],
            )?;
        }
    }
    // Sessions of these projects are not told. Each view a session builds
    // reads its project's memories again, and the history head compares
    // them with what it already shows (`summary::head::delta`): memories it
    // hasn't shown appear in the head's second message on the next rebuild
    // the session is already allowed to make. A change made outside a
    // session must never cause a prompt rebuild of its own, so nothing here
    // asks for one.
    Ok(())
}

/// How many source rows one transaction handles at most: memories and rows
/// of other tables alike, each with what hangs off it, for every target. A
/// pool's transaction holds the shared `context.db` connection, which every
/// live session's notices and views wait on, so a large pool is settled in
/// batches of this size, each in its own transaction. On Linux a batch of
/// copied memories holds the connection for tens of milliseconds, where a
/// whole pool of 5,000 held it for about 1.4 s (`pool_size_tests`).
pub(crate) const BATCH: usize = 100;

fn add(done: &mut BTreeMap<String, Rows>, to: &str, table: &str, count: u64) {
    if count > 0 {
        *done
            .entry(to.to_owned())
            .or_default()
            .entry(table.to_owned())
            .or_default() += count;
    }
}

/// What one pool's batches carry from one to the next within a round, so a
/// batch costs the same however far along the pool is: the project-keyed
/// tables, what each target held of its own, and each extra target's
/// copies. It is read from the store at the round's first batch and dropped
/// when the pool is settled, held or fails, so no batch trusts what a failed
/// (rolled back) batch left in it.
#[derive(Default)]
pub(crate) struct Progress {
    tables: Option<Vec<Table>>,
    cursors: BTreeMap<String, Cursor>,
    own: BTreeMap<String, std::sync::Arc<memories::Own>>,
    copies: BTreeMap<String, memories::Copies>,
    pub(super) transaction: Option<Transaction>,
}

enum Cursor {
    After(i64),
    Exhausted,
}

pub(super) struct Selected {
    table: Table,
    filter: String,
    ids: Vec<i64>,
}

impl Selected {
    fn rows(&self, conn: &Connection, from: &str) -> rusqlite::Result<Vec<Row>> {
        store::selected_rows(conn, &self.table, &self.filter, from, &self.ids)
    }
}

impl Progress {
    fn move_tables(
        &mut self,
        conn: &Connection,
        kind: Option<Kind>,
    ) -> rusqlite::Result<Vec<Table>> {
        if self.tables.is_none() {
            let mut tables = if kind == Some(Kind::Agent) {
                Vec::new()
            } else {
                store::discover(conn)?
            };
            if kind.is_some() {
                // Entorhinal assigns the fleet's workspace at a join. The old
                // local membership is not a decision for the canonical project.
                tables.retain(|table| table.name != "workspace_members");
                if kind == Some(Kind::Project) {
                    tables.push(store::shape(conn, "docs_proposals", "project", None)?);
                }
                for name in ["dream_schedules", "dream_locks", "dream_task_runs"] {
                    tables.push(store::shape(conn, name, "owner_id", None)?);
                }
            }
            tables.insert(0, memories::memories_table(conn)?);
            self.tables = Some(tables);
        }
        Ok(self.tables.clone().unwrap_or_default())
    }

    pub(super) fn restart_scan(&mut self) {
        self.cursors.clear();
    }

    pub(super) fn find(
        &mut self,
        conn: &Connection,
        from: &str,
        kind: Option<Kind>,
        copy: bool,
        limit: usize,
    ) -> rusqlite::Result<Vec<Selected>> {
        let holds = super::session_holds::Holds::read(conn);
        let mut selected = Vec::new();
        let mut left = limit;
        for table in self.move_tables(conn, kind)? {
            if left == 0 {
                break;
            }
            let filter = if table.column == "owner_id" {
                match kind {
                    Some(Kind::Agent) => "level = 'agent'",
                    _ => "level = 'project'",
                }
            } else if copy {
                if !COPIED.contains(&table.name.as_str())
                    && !FIRST_ONLY.contains(&table.name.as_str())
                {
                    continue;
                }
                knowledge_filter(&table.name)
            } else {
                "1"
            };
            let filter = format!("({filter}) AND ({})", holds.eligible(&table));
            let after = match self.cursors.get(&table.name) {
                Some(Cursor::After(after)) => Some(*after),
                Some(Cursor::Exhausted) => continue,
                None => None,
            };
            let ids = store::next_ids(conn, &table, &filter, from, after, left)?;
            let cursor = if ids.len() == left {
                Cursor::After(*ids.last().expect("full batch has a last row"))
            } else {
                Cursor::Exhausted
            };
            self.cursors.insert(table.name.clone(), cursor);
            if !ids.is_empty() {
                left -= ids.len();
                selected.push(Selected { table, filter, ids });
            }
        }
        Ok(selected)
    }

    fn find_legacy(
        &mut self,
        conn: &Connection,
        from: &str,
        copy: bool,
        limit: usize,
    ) -> rusqlite::Result<Vec<Selected>> {
        let selected = self.find(conn, from, None, copy, limit)?;
        if selected.is_empty() {
            // Catch rows written behind the cursor before settling the pool.
            self.restart_scan();
            self.find(conn, from, None, copy, limit)
        } else {
            Ok(selected)
        }
    }

    fn own(
        &mut self,
        conn: &Connection,
        level: &str,
        from: &str,
        to: &str,
    ) -> rusqlite::Result<std::sync::Arc<memories::Own>> {
        if !self.own.contains_key(to) {
            let own = memories::Own::load(conn, level, from, to)?;
            self.own.insert(to.to_owned(), std::sync::Arc::new(own));
        }
        Ok(std::sync::Arc::clone(&self.own[to]))
    }

    fn copies(
        &mut self,
        conn: &Connection,
        from: &str,
        to: &str,
    ) -> rusqlite::Result<&mut memories::Copies> {
        if !self.copies.contains_key(to) {
            let loaded = memories::Copies::load(conn, from, to)?;
            self.copies.insert(to.to_owned(), loaded);
        }
        Ok(self.copies.get_mut(to).expect("loaded above"))
    }
}

/// One batch of moving the rows of `from` to `to`, whose folders belong to
/// `to` alone: at most `limit` rows, in one transaction. `group` holds every
/// legacy key moving to `to`; all of them and `to` must share one workspace,
/// since membership moves too. `Nothing` means nothing is left. A batch
/// moves whole rows, so the next one, in this process or after a restart,
/// starts where it ended.
pub(crate) fn move_step(
    conn: &mut Connection,
    progress: &mut Progress,
    from: &str,
    to: &str,
    group: &BTreeSet<String>,
    now: i64,
    limit: usize,
) -> rusqlite::Result<Outcome> {
    crate::agent_data::journal::while_stable(|| {
        move_step_locked(conn, progress, from, to, group, now, limit)
    })
}

fn move_step_locked(
    conn: &mut Connection,
    progress: &mut Progress,
    from: &str,
    to: &str,
    group: &BTreeSet<String>,
    now: i64,
    limit: usize,
) -> rusqlite::Result<Outcome> {
    let selected = progress.find_legacy(conn, from, false, limit)?;
    let mut members: BTreeSet<&str> = group.iter().map(String::as_str).collect();
    members.insert(from);
    members.insert(to);
    let (outcome, time) = pace::measured(std::time::Instant::now, || {
        let before = conn.total_changes();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found = workspaces(&tx, &members)?;
        if found.len() > 1 {
            return Ok((Outcome::Held(Held::Workspaces(found)), Work::default()));
        }
        let done = move_batch(
            &tx,
            progress,
            Pair {
                from,
                to,
                join_kind: None,
            },
            now,
            &selected,
        )?;
        let work = done.work(tx.total_changes() - before);
        tx.commit()?;
        Ok((
            if selected.is_empty() {
                Outcome::Nothing
            } else {
                Outcome::Done(done.rows)
            },
            work,
        ))
    })?;
    progress.transaction = Some(time);
    Ok(outcome)
}

#[derive(Clone, Copy)]
pub(super) struct Pair<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub join_kind: Option<Kind>,
}

pub(super) struct Batch {
    pub count: usize,
    pub rows: BTreeMap<String, Rows>,
}

impl Batch {
    pub(super) fn work(&self, changes: u64) -> Work {
        Work::new(
            self.rows
                .values()
                .flat_map(|rows| rows.keys().cloned())
                .collect(),
            self.count,
            changes,
        )
    }
}

/// Move the batch inside the caller's transaction so a join can retire the
/// old outbox snapshot atomically with capturing its replacement.
pub(super) fn move_batch(
    tx: &Connection,
    progress: &mut Progress,
    Pair {
        from,
        to,
        join_kind,
    }: Pair<'_>,
    now: i64,
    selected: &[Selected],
) -> rusqlite::Result<Batch> {
    let level = match join_kind {
        Some(Kind::Agent) => "agent",
        _ => "project",
    };
    let mut done = BTreeMap::new();
    let mut count = 0;
    let mut generic_changed = false;
    let legacy_log_at = join_kind.is_none().then_some(now);
    for selection in selected {
        let table = &selection.table;
        let rows = selection.rows(tx, from)?;
        if rows.is_empty() {
            continue;
        }
        count += rows.len();
        if table.name == "memories" {
            let own = progress.own(tx, level, from, to)?;
            memories::move_some(tx, from, to, &rows, &own, now)?;
            if join_kind == Some(Kind::Project) {
                for source in &rows {
                    crate::replica::join_outbox::retire_replaced(
                        tx,
                        "memory",
                        source.int("id").unwrap(),
                        from,
                    )?;
                }
            }
        } else {
            let before = tx.total_changes();
            for row in &rows {
                if table.name == "docs_proposals" {
                    crate::docs_proposals::move_joined(tx, row.int("id").unwrap(), to, now)?;
                    continue;
                }
                store::move_row(tx, table, row, from, to, legacy_log_at)?;
                if join_kind == Some(Kind::Project) {
                    let kind = match table.name.as_str() {
                        "memory_observations" => Some("observation"),
                        "primers" => Some("primer"),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        crate::replica::join_outbox::retire_replaced(
                            tx,
                            kind,
                            row.int("id").unwrap(),
                            from,
                        )?;
                    }
                }
            }
            generic_changed |= tx.total_changes() != before;
        }
        add(&mut done, to, &table.name, rows.len() as u64);
    }
    if join_kind.is_some() && generic_changed {
        // The wake revision needs the sequence to advance even for a batch
        // with no memories. Only memory-level entries are read back by the
        // mover, so generic rows can share one entry in their transaction.
        store::log(tx, from, to, "join_batch", "*", "joined_batch", None, now)?;
    }
    if !done.is_empty() && level == "project" {
        after_rows(tx, from, join_kind.is_none().then_some(to), &[to], now)?;
    }
    Ok(Batch { count, rows: done })
}

/// One batch of copying the knowledge rows of `from` to every one of
/// `targets`, which all claim the key's folders: at most `limit` source
/// rows, in one transaction. The originals move to the first target by id,
/// keeping their ids (sync records and the rows left behind name them);
/// every other target gets its own copies with new ids. A source is copied
/// and moved in the same batch, so it is never copied twice. A session's
/// project mapping moves to the first target and is not copied; the rest of
/// a session's rows stay under the key. A project registered later gets
/// nothing: the pool is copied once, to the projects that claim the key when
/// it is.
pub(crate) fn copy_step(
    conn: &mut Connection,
    progress: &mut Progress,
    from: &str,
    targets: &BTreeSet<String>,
    now: i64,
    limit: usize,
) -> rusqlite::Result<Outcome> {
    crate::agent_data::journal::while_stable(|| {
        copy_step_locked(conn, progress, from, targets, now, limit)
    })
}

fn copy_step_locked(
    conn: &mut Connection,
    progress: &mut Progress,
    from: &str,
    targets: &BTreeSet<String>,
    now: i64,
    limit: usize,
) -> rusqlite::Result<Outcome> {
    let mut ordered = targets.iter();
    let Some(first) = ordered.next() else {
        return Ok(Outcome::Nothing);
    };
    let extras: Vec<&String> = ordered.collect();
    let selected = progress.find_legacy(conn, from, true, limit)?;
    if selected.is_empty() {
        return Ok(Outcome::Nothing);
    }
    let (outcome, time) = pace::measured(std::time::Instant::now, || {
        let before = conn.total_changes();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut done: BTreeMap<String, Rows> = BTreeMap::new();
        let mut tables = Vec::new();
        let mut count = 0;
        for selection in &selected {
            let table = &selection.table;
            let rows = selection.rows(&tx, from)?;
            if rows.is_empty() {
                continue;
            }
            tables.push(table.name.clone());
            count += rows.len();
            if table.name == "memories" {
                let sources = &rows;
                let ids: Vec<i64> = sources.iter().filter_map(|row| row.int("id")).collect();
                for to in &extras {
                    let own = progress.own(&tx, "project", from, to)?;
                    // Read before this batch's copies exist, which `record` adds.
                    let copies = progress.copies(&tx, from, to)?;
                    let (copied, made) = memories::copy_some(&tx, from, to, sources, &own, now)?;
                    copies.record(&tx, &made)?;
                    let linked = memories::copy_links(&tx, from, to, &ids, &copies.map, now)?;
                    for (table, count) in copied.into_iter().chain(linked) {
                        add(&mut done, to, &table, count);
                    }
                }
                let own = progress.own(&tx, "project", from, first)?;
                memories::move_some(&tx, from, first, sources, &own, now)?;
                add(&mut done, first, "memories", sources.len() as u64);
                continue;
            }
            let vectors = if table.name == "git_commits" {
                commit_vectors(&tx)?
            } else {
                None
            };
            let copied_to: &[&String] = if FIRST_ONLY.contains(&table.name.as_str()) {
                &[]
            } else {
                &extras
            };
            for to in copied_to {
                // Memories come first, so a copied watermark can name the
                // copies every memory batch before it made.
                let ids = if table.name == "memory_embedding_watermarks" {
                    progress.copies(&tx, from, to)?.map.clone()
                } else {
                    BTreeMap::new()
                };
                for row in &rows {
                    let adjusted = copy_adjustments(&table.name, row, to, &ids);
                    store::copy_row(&tx, table, row, from, to, now, adjusted)?;
                    if let Some(vectors) = &vectors {
                        let copied = copy_commit_vectors(&tx, vectors, row, from, to, now)?;
                        add(&mut done, to, &vectors.name, copied);
                    }
                }
                add(&mut done, to, &table.name, rows.len() as u64);
            }
            // A moved commit's vectors follow it through their foreign key.
            for row in &rows {
                store::move_row(&tx, table, row, from, first, Some(now))?;
            }
            add(&mut done, first, &table.name, rows.len() as u64);
        }
        if !done.is_empty() {
            let reached: Vec<&str> = targets.iter().map(String::as_str).collect();
            after_rows(&tx, from, None, &reached, now)?;
        }
        let work = Work::new(tables, count, tx.total_changes() - before);
        tx.commit()?;
        Ok((Outcome::Done(done), work))
    })?;
    progress.transaction = Some(time);
    Ok(outcome)
}

/// The table of commit vectors, when the store has one.
fn commit_vectors(conn: &Connection) -> rusqlite::Result<Option<Table>> {
    if !store::table_exists(conn, "git_commit_embeddings")? {
        return Ok(None);
    }
    store::shape(conn, "git_commit_embeddings", "project_path", None).map(Some)
}

/// Copy the vectors of `commit`, a commit of `from`, to `to`'s row of the
/// same commit, which the copy just made or `to` already had. A vector `to`
/// already has for a model stays as it is. Returns the vectors copied.
fn copy_commit_vectors(
    conn: &Connection,
    vectors: &Table,
    commit: &Row,
    from: &str,
    to: &str,
    now: i64,
) -> rusqlite::Result<u64> {
    let sha = commit.get("sha");
    let mut copied = 0;
    for vector in store::rows(
        conn,
        vectors,
        "project_path = ? AND sha = ?",
        &[Value::Text(from.to_owned()), sha.clone()],
    )? {
        let held = conn
            .prepare_cached(
                "SELECT 1 FROM git_commit_embeddings
                  WHERE project_path = ?1 AND sha = ?2 AND model_id = ?3",
            )?
            .exists(params![to, sha, vector.get("model_id")])?;
        if held {
            continue;
        }
        let key = store::row_key(vectors, &vector);
        let made = store::insert_copy(
            conn,
            vectors,
            &vector,
            &[("project_path", Value::Text(to.to_owned()))],
        )?;
        store::log(
            conn,
            from,
            to,
            &vectors.name,
            &key,
            "copied",
            Some(&made),
            now,
        )?;
        copied += 1;
    }
    Ok(copied)
}
/// What a copied row changes besides its project, so the copy stays valid
/// beside the original: a journal entry's decision key is unique, and an
/// embedding watermark names memory ids, which are the copies' now.
fn copy_adjustments(
    table: &str,
    row: &Row,
    to: &str,
    ids: &BTreeMap<i64, i64>,
) -> Vec<(&'static str, Value)> {
    match table {
        "memory_journal" => vec![(
            "decision_key",
            Value::Text(format!(
                "{}@{to}",
                row.text("decision_key").unwrap_or_default()
            )),
        )],
        "memory_embedding_watermarks" => ["written_memory_id", "embedded_memory_id"]
            .into_iter()
            .map(|column| {
                // Every memory up to the watermark is covered, so the copy's
                // watermark is the newest copy of a memory up to it.
                let value = match row.int(column) {
                    Some(mark) => Value::Integer(
                        ids.range(..=mark)
                            .map(|(_, copy)| *copy)
                            .max()
                            .unwrap_or(mark),
                    ),
                    None => Value::Null,
                };
                (column, value)
            })
            .collect(),
        _ => Vec::new(),
    }
}
