//! What a fleet join's batch will touch, read before the batch takes
//! SQLite's write lock.
//!
//! Every live session's notices and views wait while a batch holds the
//! write lock. When a project's rows have not been read for a while, their
//! pages are not in the operating system's file cache, and each statement of
//! the batch then waits for the disk while it holds the lock: on a large
//! store a batch of one row held the lock for more than half a second,
//! nearly all of it in its statements. So the plain read that finds a
//! batch's rows also reads what the batch's write will read: the full rows
//! (every column, so the overflow pages of a large value come along), the
//! rows changed alongside them, the rows its collision checks find, and the
//! index entries the write will remove, add or look up. The write then
//! finds those pages in memory.
//!
//! Nothing read here is used by the write. The write reads every row again
//! under the lock and decides from what it finds there, so a row that
//! changed in between is handled as it always was. What is read here is
//! dropped at the end of the batch; only the schema facts (columns, indexes
//! and foreign keys) are kept for the next one. A guess here that misses
//! (a value the write computes differently, a table the write does not
//! reach) only costs a page the write then reads itself.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, Statement};

use super::memories;
use super::pool::{Pair, Progress, Selected};
use super::store::{self, quoted, Row, Table};
use crate::replica::join_status::Kind;

/// One index of a table, as far as a lookup by column values reaches it.
struct Index {
    /// The key columns in key order, up to the first expression.
    columns: Vec<String>,
    /// `SELECT 1 FROM <table> INDEXED BY <index> WHERE `, or without the
    /// `INDEXED BY` when SQLite refuses it for this index.
    select: String,
    /// ` AND (<condition>)` for a partial index, which a lookup through it
    /// must state; empty otherwise.
    partial: String,
}

/// What a batch needs to know about one table.
#[derive(Default)]
struct Shape {
    exists: bool,
    /// The table stores its rows by rowid, which every index entry ends with.
    has_rowid: bool,
    columns: Vec<String>,
    /// The column that is the rowid, when the table has one.
    rowid: Option<String>,
    indexes: Vec<Index>,
}

/// A foreign key from `child` to `parent`.
struct ForeignKey {
    parent: String,
    child: String,
    /// Child column, and the parent column it names.
    columns: Vec<(String, String)>,
    /// The child rows change with a parent key that changes or goes.
    on_update: bool,
    on_delete: bool,
}

/// What a batch's write does to a row: the index entries it reaches.
#[derive(Clone, Copy)]
enum Write<'a> {
    /// A new row, given as its expected image: an entry in every index.
    Insert,
    /// A row that goes, or whose columns change in ways not known here:
    /// every index entry of the row as it is.
    Delete,
    /// A row whose columns become these: the old and the new entry of each
    /// index whose columns change.
    Update(&'a Row),
}

/// The schema facts kept from one batch to the next of one join.
#[derive(Default)]
pub(super) struct PreRead {
    shapes: BTreeMap<String, Rc<Shape>>,
    foreign_keys: Option<Rc<Vec<ForeignKey>>>,
}

impl PreRead {
    /// Read what one batch of `selected` rows of `pair` will touch.
    pub(super) fn batch(
        &mut self,
        conn: &Connection,
        progress: &Progress,
        pair: Pair<'_>,
        selected: &[Selected],
        now: i64,
    ) -> rusqlite::Result<()> {
        let level = match pair.join_kind {
            Some(Kind::Agent) => "agent",
            _ => "project",
        };
        let mut batch = Batch::new(conn, self);
        batch.common()?;
        let legacy = !mc_db::shared_store::change_over::started(conn)?;
        let mut generic = false;
        let mut any = false;
        for selection in selected {
            let rows = selection.rows(conn, pair.from)?;
            if rows.is_empty() {
                continue;
            }
            any = true;
            if selection.table.name == "memories" {
                if !progress.has_own(pair.to) {
                    // The first batch of a round reads what the target
                    // held of its own, inside the lock.
                    memories::Own::load(conn, level, pair.from, pair.to)?;
                }
                let table = memories::memories_table(conn)?;
                let ids: Vec<Value> = rows.iter().map(|row| row.get("id").clone()).collect();
                let globals: Vec<Value> = rows
                    .iter()
                    .map(|row| row.get("global_id").clone())
                    .filter(|global| *global != Value::Null)
                    .collect();
                // What hangs off the batch's memories, read in a statement
                // per table rather than one per memory.
                for (table, column) in [
                    ("replica_outbox", "local_id"),
                    ("replica_ids", "local_id"),
                    ("replica_derived", "local_id"),
                    ("memory_clause_evidence", "memory_id"),
                    ("memory_classification_items", "memory_id"),
                    ("memory_verifications", "memory_id"),
                ] {
                    if !legacy && table == "replica_outbox" {
                        continue;
                    }
                    batch.prefetch(table, column, &ids)?;
                }
                batch.prefetch("replica_ids", "global_id", &globals)?;
                for row in &rows {
                    batch.memory(&table, row, pair, now)?;
                }
            } else {
                generic = true;
                for row in &rows {
                    batch.generic(&selection.table, row, pair)?;
                }
            }
        }
        if generic {
            batch.logged(pair, "join_batch", "*", "joined_batch", None, now)?;
        }
        if any && level == "project" {
            // A batch that moved project rows asks for a fresh git sweep.
            for row in batch.rows_of(
                "git_sweep_coordinator",
                "project_path = ?1",
                &[text(pair.to)],
            )? {
                let mut cleared = row.clone();
                for column in ["lease_holder", "lease_expires_at", "last_swept_at"] {
                    cleared.set(column, Value::Null);
                }
                batch.touch("git_sweep_coordinator", &row, Write::Update(&cleared))?;
            }
        }
        batch.flush()
    }

    /// Read what one step of the outbox cleanup after a project's rows will
    /// touch: the same rows it selects, with their index entries.
    pub(super) fn cleanup(
        &mut self,
        conn: &Connection,
        old: &str,
        limit: usize,
    ) -> rusqlite::Result<()> {
        if mc_db::shared_store::change_over::started(conn)? {
            return Ok(());
        }
        let mut batch = Batch::new(conn, self);
        batch.common()?;
        batch.cleanup(old, limit)?;
        batch.flush()
    }
}

impl Batch<'_, '_> {
    fn cleanup(&mut self, old: &str, limit: usize) -> rusqlite::Result<()> {
        let batch = self;
        let limit = Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX));
        let ids = batch.rows_of(
            "replica_ids",
            "owner = ?1 AND subject IS NOT NULL
               AND (kind = 'primer' OR (kind = 'memory' AND level = 'project')) LIMIT ?2",
            &[text(old), limit.clone()],
        )?;
        for row in &ids {
            batch.touch("replica_ids", row, Write::Delete)?;
        }
        if !ids.is_empty() {
            return Ok(());
        }
        if !batch.shape("replica_outbox")?.exists {
            return Ok(());
        }
        let entries = batch.read(
            &format!(
                "SELECT * FROM replica_outbox o WHERE {} = ?1
                  ORDER BY change = 'delete' DESC, id LIMIT ?2",
                crate::replica::join_outbox::fixed_project()
            ),
            &[text(old), limit],
        )?;
        for entry in &entries {
            batch.touch("replica_outbox", entry, Write::Delete)?;
            let local = entry.get("local_id").clone();
            if let Value::Text(kind) = entry.get("kind").clone() {
                batch.replica(&kind, &local, entry.get("global_id"), entry.get("revision"))?;
                if kind == "memory" {
                    batch.rows_of("memories", "id = ?1", &[local])?;
                }
            }
        }
        Ok(())
    }
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

/// Read every column of every row, so that a large value's overflow pages
/// are read too.
fn read_all(statement: &mut Statement<'_>, params: &[Value]) -> rusqlite::Result<Vec<Row>> {
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let rows = statement
        .query_map(params_from_iter(params.iter()), |row| {
            names
                .iter()
                .enumerate()
                .map(|(index, name)| Ok((name.clone(), row.get::<_, Value>(index)?)))
                .collect::<rusqlite::Result<Vec<_>>>()
                .map(Row)
        })?
        .collect();
    rows
}

/// The condition of a partial index: what follows its last `WHERE`.
fn partial_condition(sql: &str) -> Option<&str> {
    let upper = sql.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let mut at = upper.len();
    while let Some(found) = upper[..at].rfind("WHERE") {
        let before = found.checked_sub(1).map(|index| bytes[index]);
        let after = bytes.get(found + 5).copied();
        let apart = |byte: Option<u8>| {
            byte.is_some_and(|byte| byte.is_ascii_whitespace() || byte == b'(' || byte == b')')
        };
        if apart(before) && apart(after) {
            return Some(sql[found + 5..].trim().trim_end_matches(';'));
        }
        at = found;
    }
    None
}

/// One batch's reads. Its statements are its own, so they don't push the
/// write's statements out of the connection's statement cache.
struct Batch<'c, 's> {
    conn: &'c Connection,
    schema: &'s mut PreRead,
    statements: HashMap<String, Statement<'c>>,
    foreign_keys_on: Option<bool>,
    legacy_replica: Option<bool>,
    /// Index lookups waiting for [`Batch::flush`], by statement.
    probes: BTreeMap<String, Vec<serde_json::Value>>,
    /// The last row of each table an insert goes to, read once per batch.
    lasts: HashMap<String, Option<Row>>,
    /// Rows read for a whole batch at once ([`Batch::prefetch`]), by table
    /// and column, then by the column's value (as JSON text).
    fetched: HashMap<(String, String), HashMap<String, Vec<Row>>>,
}

/// A key value as JSON, for a lookup list; `None` for a blob.
fn json(value: &Value) -> Option<serde_json::Value> {
    match value {
        Value::Null => Some(serde_json::Value::Null),
        Value::Integer(value) => Some((*value).into()),
        Value::Real(value) => serde_json::Number::from_f64(*value).map(serde_json::Value::Number),
        Value::Text(value) => Some(value.clone().into()),
        Value::Blob(_) => None,
    }
}

impl<'c, 's> Batch<'c, 's> {
    fn new(conn: &'c Connection, schema: &'s mut PreRead) -> Self {
        Self {
            conn,
            schema,
            statements: HashMap::new(),
            foreign_keys_on: None,
            legacy_replica: None,
            probes: BTreeMap::new(),
            lasts: HashMap::new(),
            fetched: HashMap::new(),
        }
    }

    /// Read the rows of `table` whose `column` is one of `values` in one
    /// statement, for [`Batch::rows_where`] to hand out row by row.
    fn prefetch(&mut self, table: &str, column: &str, values: &[Value]) -> rusqlite::Result<()> {
        let keys: Vec<serde_json::Value> = values.iter().filter_map(json).collect();
        let rows = self.rows_of(
            table,
            &format!("{} IN (SELECT value FROM json_each(?1))", quoted(column)),
            &[Value::Text(
                serde_json::Value::Array(keys.clone()).to_string(),
            )],
        )?;
        let mut grouped: HashMap<String, Vec<Row>> = keys
            .iter()
            .map(|key| (key.to_string(), Vec::new()))
            .collect();
        for row in rows {
            if let Some(key) = json(row.get(column)) {
                grouped.entry(key.to_string()).or_default().push(row);
            }
        }
        self.fetched
            .insert((table.to_owned(), column.to_owned()), grouped);
        Ok(())
    }

    /// The rows of `table` whose `column` is `value`: from a prefetch of
    /// that column when the batch made one, or read now.
    fn rows_where(
        &mut self,
        table: &str,
        column: &str,
        value: &Value,
    ) -> rusqlite::Result<Vec<Row>> {
        if let (Some(fetched), Some(key)) = (
            self.fetched.get(&(table.to_owned(), column.to_owned())),
            json(value),
        ) {
            if let Some(rows) = fetched.get(&key.to_string()) {
                return Ok(rows.clone());
            }
        }
        self.rows_of(
            table,
            &format!("{} = ?1", quoted(column)),
            std::slice::from_ref(value),
        )
    }

    fn read(&mut self, sql: &str, params: &[Value]) -> rusqlite::Result<Vec<Row>> {
        if !self.statements.contains_key(sql) {
            let statement = self.conn.prepare(sql)?;
            self.statements.insert(sql.to_owned(), statement);
        }
        read_all(
            self.statements.get_mut(sql).expect("prepared above"),
            params,
        )
    }

    /// The rows of `table` matching `filter`, or none when the store has no
    /// such table. A table with a rowid is read through it, with the rowid,
    /// so that the table's own pages are read even when an index holds every
    /// column the filter names.
    fn rows_of(
        &mut self,
        table: &str,
        filter: &str,
        params: &[Value],
    ) -> rusqlite::Result<Vec<Row>> {
        let shape = self.shape(table)?;
        if !shape.exists {
            return Ok(Vec::new());
        }
        let name = quoted(table);
        let sql = if shape.has_rowid {
            format!("SELECT rowid AS \"rowid\", * FROM {name} WHERE rowid IN (SELECT rowid FROM {name} WHERE {filter})")
        } else {
            format!("SELECT * FROM {name} WHERE {filter}")
        };
        self.read(&sql, params)
    }

    /// Pages every write reads whatever it changes: the schema table, which
    /// `store::table_exists` scans; the small tables the capture triggers
    /// consult on every change; and the bookkeeping records of each
    /// full-text index.
    fn common(&mut self) -> rusqlite::Result<()> {
        let names: Vec<String> = self
            .read("SELECT type, name FROM sqlite_master", &[])?
            .into_iter()
            .filter_map(|row| row.text("name").map(str::to_owned))
            .collect();
        for table in ["sqlite_sequence", "replica_applying", "replica_writer"] {
            self.rows_of(table, "1", &[])?;
        }
        for name in names {
            if name.ends_with("_fts_config") {
                self.rows_of(&name, "1", &[])?;
            } else if name.ends_with("_fts_data") {
                // The averages record and the structure record.
                self.rows_of(&name, "id IN (1, 10)", &[])?;
            }
        }
        Ok(())
    }

    fn shape(&mut self, table: &str) -> rusqlite::Result<Rc<Shape>> {
        if let Some(shape) = self.schema.shapes.get(table) {
            return Ok(Rc::clone(shape));
        }
        let shape = Rc::new(load_shape(self.conn, table)?);
        self.schema
            .shapes
            .insert(table.to_owned(), Rc::clone(&shape));
        Ok(shape)
    }

    fn foreign_keys(&mut self) -> rusqlite::Result<Rc<Vec<ForeignKey>>> {
        if let Some(keys) = &self.schema.foreign_keys {
            return Ok(Rc::clone(keys));
        }
        let keys = Rc::new(load_foreign_keys(self.conn)?);
        self.schema.foreign_keys = Some(Rc::clone(&keys));
        Ok(keys)
    }

    /// Read the index entries `write` reaches for `row` of `table`.
    fn touch(&mut self, table: &str, row: &Row, write: Write<'_>) -> rusqlite::Result<()> {
        let shape = self.shape(table)?;
        for index in &shape.indexes {
            match write {
                Write::Insert | Write::Delete => self.probe(&shape, index, row)?,
                Write::Update(new) => {
                    let changed = if index.partial.is_empty() {
                        index
                            .columns
                            .iter()
                            .any(|column| row.get(column) != new.get(column))
                    } else {
                        // A partial index's membership can change with any column.
                        row.0 != new.0
                    };
                    if changed {
                        self.probe(&shape, index, row)?;
                        self.probe(&shape, index, new)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Look `image` up through `index`, which reads the index pages down to
    /// where its entry is or would go. Only the leading columns the image
    /// names are used. Index entries end with the row's rowid, and many rows
    /// can share the other columns (every unsent change waits in one state),
    /// so the rowid, when the image has one, finds the very entry. The
    /// lookup waits for [`Batch::flush`], which makes the lookups of one
    /// index in one statement.
    fn probe(&mut self, shape: &Shape, index: &Index, image: &Row) -> rusqlite::Result<()> {
        let known = index
            .columns
            .iter()
            .take_while(|column| image.0.iter().any(|(name, _)| name == *column))
            .count();
        if known == 0 {
            return Ok(());
        }
        let mut values: Vec<&Value> = index.columns[..known]
            .iter()
            .map(|column| image.get(column))
            .collect();
        let rowid = image
            .0
            .iter()
            .find(|(name, _)| name == "rowid" || Some(name) == shape.rowid.as_ref())
            .map(|(_, value)| value)
            .filter(|_| shape.has_rowid && known == index.columns.len());
        values.extend(rowid);
        let Some(key) = values.into_iter().map(json).collect::<Option<Vec<_>>>() else {
            // A blob can't travel in the JSON list; such an entry is left
            // for the write to read.
            return Ok(());
        };
        let mut condition = index.columns[..known]
            .iter()
            .enumerate()
            .map(|(at, column)| format!("{} IS key.value->>{at}", quoted(column)))
            .collect::<Vec<_>>()
            .join(" AND ");
        if rowid.is_some() {
            condition.push_str(&format!(" AND rowid = key.value->>{known}"));
        }
        let sql = format!(
            "SELECT ({}{condition}{} LIMIT 1) FROM json_each(?1) AS key",
            index.select, index.partial
        );
        self.probes
            .entry(sql)
            .or_default()
            .push(serde_json::Value::Array(key));
        Ok(())
    }

    /// Make the lookups [`Batch::probe`] collected: one statement per index
    /// and key shape, each looking up every key of the batch.
    fn flush(&mut self) -> rusqlite::Result<()> {
        for (sql, keys) in std::mem::take(&mut self.probes) {
            let keys = serde_json::Value::Array(keys).to_string();
            if !self.statements.contains_key(&sql) {
                let statement = self.conn.prepare(&sql)?;
                self.statements.insert(sql.clone(), statement);
            }
            let statement = self.statements.get_mut(&sql).expect("prepared above");
            let mut rows = statement.query([keys])?;
            while rows.next()?.is_some() {}
        }
        Ok(())
    }

    /// The last row of a rowid table, where an insert lands.
    fn last(&mut self, table: &str) -> rusqlite::Result<Option<Row>> {
        if let Some(last) = self.lasts.get(table) {
            return Ok(last.clone());
        }
        let shape = self.shape(table)?;
        let last = if !shape.exists || shape.rowid.is_none() {
            None
        } else {
            self.read(
                &format!(
                    "SELECT * FROM {} ORDER BY rowid DESC LIMIT 1",
                    quoted(table)
                ),
                &[],
            )?
            .into_iter()
            .next()
        };
        self.lasts.insert(table.to_owned(), last.clone());
        Ok(last)
    }

    /// Read where a row with `values` (other columns null) is inserted into
    /// `table`: the last leaf of the table and each index's entry.
    fn insert(&mut self, table: &str, values: &[(&str, Value)]) -> rusqlite::Result<()> {
        let shape = self.shape(table)?;
        if !shape.exists {
            return Ok(());
        }
        let mut image = Row(shape
            .columns
            .iter()
            .map(|column| (column.clone(), Value::Null))
            .collect());
        if let Some(rowid) = &shape.rowid {
            let next = self
                .last(table)?
                .and_then(|last| last.int(rowid))
                .unwrap_or(0)
                + 1;
            image.set(rowid, Value::Integer(next));
        }
        for (column, value) in values {
            image.set(column, value.clone());
        }
        self.touch(table, &image, Write::Insert)
    }

    /// The merge log row a batch writes.
    fn logged(
        &mut self,
        pair: Pair<'_>,
        table: &str,
        row_id: &str,
        action: &str,
        target: Option<&str>,
        now: i64,
    ) -> rusqlite::Result<()> {
        self.insert(
            "identity_merge_log",
            &[
                ("from_identity", text(pair.from)),
                ("to_identity", text(pair.to)),
                ("table_name", text(table)),
                ("row_id", text(row_id)),
                ("action", text(action)),
                ("target_row_id", target.map_or(Value::Null, text)),
                ("merged_at", Value::Integer(now)),
            ],
        )
    }

    /// What the sharing capture writes for a change of row `local` of
    /// `kind`: its outbox entries, which a change joins or replaces, a new
    /// entry, its global id's record, and for a memory the record of a
    /// derived archive and the clause evidence a raised revision carries.
    fn replica(
        &mut self,
        kind: &str,
        local: &Value,
        global: &Value,
        revision: &Value,
    ) -> rusqlite::Result<()> {
        let legacy = match self.legacy_replica {
            Some(legacy) => legacy,
            None => {
                let legacy = !mc_db::shared_store::change_over::started(self.conn)?;
                self.legacy_replica = Some(legacy);
                legacy
            }
        };
        let kind_value = text(kind);
        let of_kind = |row: &Row| row.text("kind") == Some(kind);
        if legacy {
            for entry in self.rows_where("replica_outbox", "local_id", local)? {
                if of_kind(&entry) {
                    self.touch("replica_outbox", &entry, Write::Delete)?;
                }
            }
            self.insert(
                "replica_outbox",
                &[
                    ("kind", kind_value),
                    ("local_id", local.clone()),
                    ("revision", revision.clone()),
                    ("state", text("pending")),
                ],
            )?;
        }
        let mut ids: Vec<Row> = self
            .rows_where("replica_ids", "local_id", local)?
            .into_iter()
            .filter(of_kind)
            .collect();
        if *global != Value::Null {
            ids.extend(self.rows_where("replica_ids", "global_id", global)?);
        }
        for row in &ids {
            self.touch("replica_ids", row, Write::Delete)?;
        }
        if kind == "memory" {
            for row in self.rows_where("replica_derived", "local_id", local)? {
                self.touch("replica_derived", &row, Write::Delete)?;
            }
            for row in self.rows_where("memory_clause_evidence", "memory_id", local)? {
                let mut carried = row.clone();
                carried.set("revision", revision.clone());
                self.touch("memory_clause_evidence", &carried, Write::Insert)?;
            }
        }
        Ok(())
    }

    /// One memory of the batch: what `memories::move_some` reads and writes
    /// for it.
    fn memory(
        &mut self,
        table: &Table,
        source: &Row,
        pair: Pair<'_>,
        now: i64,
    ) -> rusqlite::Result<()> {
        let id = source.int("id").unwrap_or_default();
        let project = source.text("level") == Some("project");
        if project {
            // The memory's open scoring item moves, or goes when the
            // target already has one.
            for item in self.rows_where(
                "memory_classification_items",
                "memory_id",
                &Value::Integer(id),
            )? {
                if item.text("project_path") == Some(pair.from) {
                    let mut moved = item.clone();
                    moved.set("project_path", text(pair.to));
                    self.touch("memory_classification_items", &item, Write::Delete)?;
                    self.touch("memory_classification_items", &moved, Write::Insert)?;
                }
            }
        }
        let mut moved = source.clone();
        moved.set("owner_id", text(pair.to));
        if project && source.text("source_project_id") == Some(pair.from) {
            moved.set("source_project_id", text(pair.to));
        }
        if let Some(revision) = source.int("revision") {
            // The sharing capture may raise the revision of a sent memory.
            moved.set("revision", Value::Integer(revision + 1));
        }
        let mut action = "rekeyed";
        let mut target = None;
        let duplicate = if memories::is_live(source) {
            memories::live_duplicate(self.conn, table, source, pair.to)?
        } else {
            None
        };
        if let Some(survivor) = duplicate {
            if memories::same_text(&survivor, source) {
                let survivor_id = survivor.int("id").unwrap_or_default();
                moved.set("status", text("archived"));
                moved.set("superseded_by_memory_id", Value::Integer(survivor_id));
                moved.set("updated_at", Value::Integer(now));
                action = "superseded";
                target = Some(survivor_id.to_string());
                // The survivor absorbs the duplicate's history, which
                // rewrites many of its columns, and takes its verifications.
                self.touch("memories", &survivor, Write::Delete)?;
                self.replica(
                    "memory",
                    survivor.get("id"),
                    survivor.get("global_id"),
                    survivor.get("revision"),
                )?;
                let mut verifications =
                    self.rows_where("memory_verifications", "memory_id", &Value::Integer(id))?;
                verifications.extend(self.rows_where(
                    "memory_verifications",
                    "memory_id",
                    &Value::Integer(survivor_id),
                )?);
                for verification in verifications {
                    self.touch("memory_verifications", &verification, Write::Delete)?;
                    let mut taken = verification.clone();
                    taken.set("memory_id", Value::Integer(survivor_id));
                    self.touch("memory_verifications", &taken, Write::Insert)?;
                }
            } else {
                moved.set(
                    "normalized_hash",
                    text(&memories::conflict_hash(source, id)),
                );
            }
        }
        self.touch("memories", source, Write::Update(&moved))?;
        self.replica(
            "memory",
            moved.get("id"),
            moved.get("global_id"),
            moved.get("revision"),
        )?;
        self.logged(
            pair,
            "memories",
            &id.to_string(),
            action,
            target.as_deref(),
            now,
        )
    }

    /// One row of another table: what `store::move_row` (or the docs
    /// proposal mover) reads and writes for it.
    fn generic(&mut self, table: &Table, row: &Row, pair: Pair<'_>) -> rusqlite::Result<()> {
        if table.name == "docs_proposals" {
            self.rows_of(
                "docs_proposals",
                "project = ?1 AND status = 'pending'",
                &[text(pair.to)],
            )?;
            let mut moved = row.clone();
            moved.set("project", text(pair.to));
            return self.touch("docs_proposals", row, Write::Update(&moved));
        }
        let mut moved = row.clone();
        moved.set(&table.column, text(pair.to));
        match store::collision(self.conn, table, row, row, pair.to)? {
            Some(target) => {
                // The target keeps its row and takes the larger progress
                // values; the source row goes.
                self.touch(&table.name, &target, Write::Delete)?;
                self.touch(&table.name, row, Write::Delete)?;
                self.children(&table.name, row, None)?;
                if table.name == "git_commits" {
                    self.commit_search(row, None, pair)?;
                }
            }
            None => {
                self.touch(&table.name, row, Write::Update(&moved))?;
                self.children(&table.name, row, Some(&moved))?;
                if table.name == "git_commits" {
                    self.commit_search(row, Some(&moved), pair)?;
                }
            }
        }
        let kind = match table.name.as_str() {
            "memory_observations" => Some("observation"),
            "primers" => Some("primer"),
            _ => None,
        };
        if let Some(kind) = kind {
            let next = row
                .int("revision")
                .map_or(Value::Null, |revision| Value::Integer(revision + 1));
            self.replica(kind, row.get("id"), row.get("global_id"), &next)?;
        }
        Ok(())
    }

    /// The rows of other tables whose foreign keys name `row` of `parent`:
    /// SQLite looks them up when a key they name changes or goes, and
    /// changes them when the key cascades.
    fn children(&mut self, parent: &str, row: &Row, moved: Option<&Row>) -> rusqlite::Result<()> {
        if self.foreign_keys_on.is_none() {
            let on: bool = self
                .conn
                .query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
            self.foreign_keys_on = Some(on);
        }
        if self.foreign_keys_on != Some(true) {
            return Ok(());
        }
        let keys = self.foreign_keys()?;
        for key in keys.iter().filter(|key| key.parent == parent) {
            let reached = match moved {
                Some(moved) => key
                    .columns
                    .iter()
                    .any(|(_, column)| row.get(column) != moved.get(column)),
                None => true,
            };
            if !reached {
                continue;
            }
            let filter = key
                .columns
                .iter()
                .enumerate()
                .map(|(at, (child, _))| format!("{} IS ?{}", quoted(child), at + 1))
                .collect::<Vec<_>>()
                .join(" AND ");
            let values: Vec<Value> = key
                .columns
                .iter()
                .map(|(_, column)| row.get(column).clone())
                .collect();
            for child in self.rows_of(&key.child, &filter, &values)? {
                match moved {
                    Some(moved) if key.on_update => {
                        let mut follows = child.clone();
                        for (column, parent_column) in &key.columns {
                            follows.set(column, moved.get(parent_column).clone());
                        }
                        self.touch(&key.child, &child, Write::Update(&follows))?;
                    }
                    None if key.on_delete => self.touch(&key.child, &child, Write::Delete)?,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// A commit's search entry, which a trigger replaces when the commit
    /// changes project: the old entry and its stored text, and where the
    /// new one goes.
    fn commit_search(
        &mut self,
        row: &Row,
        moved: Option<&Row>,
        pair: Pair<'_>,
    ) -> rusqlite::Result<()> {
        let sha = row.get("sha").clone();
        for entry in self.rows_of(
            "git_commit_fts_rowid_map",
            "project_path = ?1 AND sha = ?2",
            &[text(pair.from), sha.clone()],
        )? {
            self.touch("git_commit_fts_rowid_map", &entry, Write::Delete)?;
            let search = entry.get("fts_rowid").clone();
            self.rows_of(
                "git_commits_fts_content",
                "id = ?1",
                std::slice::from_ref(&search),
            )?;
            self.rows_of("git_commits_fts_docsize", "id = ?1", &[search])?;
        }
        if moved.is_some() {
            // The new search entry is appended: its text, size record and
            // segment index entries go after the last ones.
            let next = self
                .last("git_commits_fts_content")?
                .and_then(|last| last.int("id"))
                .map_or(Value::Null, |id| Value::Integer(id + 1));
            self.last("git_commits_fts_docsize")?;
            if self.shape("git_commits_fts_idx")?.exists {
                self.read(
                    "SELECT * FROM git_commits_fts_idx ORDER BY segid DESC, term DESC LIMIT 1",
                    &[],
                )?;
            }
            self.insert(
                "git_commit_fts_rowid_map",
                &[
                    ("fts_rowid", next),
                    ("project_path", text(pair.to)),
                    ("sha", sha),
                ],
            )?;
        }
        Ok(())
    }
}

fn load_shape(conn: &Connection, table: &str) -> rusqlite::Result<Shape> {
    let sql: Option<Option<String>> = conn
        .prepare("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1")?
        .query_row([table], |row| row.get(0))
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            error => Err(error),
        })?;
    let Some(sql) = sql else {
        return Ok(Shape::default());
    };
    let info: Vec<(String, String, i64)> = conn
        .prepare(&format!("PRAGMA table_info({})", quoted(table)))?
        .query_map([], |row| Ok((row.get(1)?, row.get(2)?, row.get(5)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let without_rowid = sql
        .as_deref()
        .is_some_and(|sql| sql.to_ascii_uppercase().contains("WITHOUT ROWID"));
    let virtual_table = sql
        .as_deref()
        .is_some_and(|sql| sql.to_ascii_uppercase().contains("VIRTUAL TABLE"));
    let keys: Vec<&(String, String, i64)> = info.iter().filter(|(_, _, pk)| *pk > 0).collect();
    let rowid = match keys.as_slice() {
        [(name, kind, _)]
            if !without_rowid && !virtual_table && kind.eq_ignore_ascii_case("INTEGER") =>
        {
            Some(name.clone())
        }
        _ => None,
    };
    let listed: Vec<(String, bool)> = conn
        .prepare(&format!("PRAGMA index_list({})", quoted(table)))?
        .query_map([], |row| Ok((row.get(1)?, row.get::<_, i64>(4)? == 1)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut indexes = Vec::new();
    for (name, partial) in listed {
        let members: Vec<(i64, Option<String>, bool)> = conn
            .prepare(&format!("PRAGMA index_xinfo({})", quoted(&name)))?
            .query_map([], |row| {
                Ok((row.get(1)?, row.get(2)?, row.get::<_, i64>(5)? == 1))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let columns: Vec<String> = members
            .into_iter()
            .filter(|(_, _, key)| *key)
            .map_while(|(cid, column, _)| column.filter(|_| cid >= 0))
            .collect();
        if columns.is_empty() {
            continue;
        }
        let partial = if partial {
            let sql: Option<String> = conn
                .prepare("SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1")?
                .query_row([&name], |row| row.get(0))?;
            match sql.as_deref().and_then(partial_condition) {
                Some(condition) => format!(" AND ({condition})"),
                // A partial index whose condition can't be found is left out.
                None => continue,
            }
        } else {
            String::new()
        };
        let full = columns
            .iter()
            .map(|column| format!("{} IS NULL", quoted(column)))
            .collect::<Vec<_>>()
            .join(" AND ");
        // SQLite refuses a named index in a few cases (an autoindex of some
        // tables, a collation the lookup doesn't use); its planner then
        // picks the index itself for a lookup on all of the key's columns.
        let hinted = format!(
            "SELECT 1 FROM {} INDEXED BY {} WHERE ",
            quoted(table),
            quoted(&name)
        );
        let plain = format!("SELECT 1 FROM {} WHERE ", quoted(table));
        let select = [hinted, plain].into_iter().find(|select| {
            conn.prepare(&format!("{select}{full}{partial} LIMIT 1"))
                .is_ok()
        });
        if let Some(select) = select {
            indexes.push(Index {
                columns,
                select,
                partial,
            });
        }
    }
    Ok(Shape {
        exists: true,
        has_rowid: !without_rowid && !virtual_table,
        columns: info.into_iter().map(|(name, _, _)| name).collect(),
        rowid,
        indexes,
    })
}

fn load_foreign_keys(conn: &Connection) -> rusqlite::Result<Vec<ForeignKey>> {
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut keys = Vec::new();
    for child in tables {
        type Member = (i64, String, String, Option<String>, String, String);
        let members: Vec<Member> = conn
            .prepare(&format!("PRAGMA foreign_key_list({})", quoted(&child)))?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut grouped: BTreeMap<i64, ForeignKey> = BTreeMap::new();
        let mut unnamed = Vec::new();
        for (id, parent, from, to, on_update, on_delete) in members {
            // A key naming the parent's primary key implicitly is left out;
            // the module's schema names its parent columns.
            let Some(to) = to else {
                unnamed.push(id);
                continue;
            };
            let changes = |action: &str| !matches!(action, "NO ACTION" | "RESTRICT");
            grouped
                .entry(id)
                .or_insert_with(|| ForeignKey {
                    parent,
                    child: child.clone(),
                    columns: Vec::new(),
                    on_update: changes(&on_update),
                    on_delete: changes(&on_delete),
                })
                .columns
                .push((from, to));
        }
        keys.extend(
            grouped
                .into_iter()
                .filter(|(id, _)| !unnamed.contains(id))
                .map(|(_, key)| key),
        );
    }
    Ok(keys)
}
