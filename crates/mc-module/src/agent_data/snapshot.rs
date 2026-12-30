//! The snapshot of one session's moved rows, and the fingerprint and
//! collision count a receiver compares it with.
//!
//! A snapshot is one byte string:
//!
//! - a 4-byte big-endian length of the header;
//! - the header, as RFC 8785 canonical JSON ([`Header`]);
//! - the body: each moved table in [`MOVED`] order, one line per row, each
//!   line the canonical JSON of `[table, row]` and a newline. Rows are in
//!   source row-id order, publications in their backlog order.
//!
//! A row leaves out its own row id and every column the receiver assigns,
//! writes each reference as the natural key of the row it names, a
//! publication's `commit_order` as its rank among the moved publications,
//! and a fact's logical state: a fact waiting for a second turn reads
//! `retryable` whether or not a move holds it reserved. So the body holds
//! nothing that differs between two machines holding the same rows, and
//! the fingerprint of a session, the SHA-256 of the body encoded from its
//! current rows, is the same before and after a move.
//!
//! One line is not a row of the store but written for the snapshot: what
//! the source's memory and note numbers mean to the chat
//! ([`crate::moved_numbers`]). It differs from computer to computer and
//! changes with every memory of the project, so the fingerprint and every
//! baseline leave it out: it never makes a copy look changed.

use std::collections::{BTreeMap, HashMap, HashSet};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::moved::{self, Mark, Reassigned, Required, Scope, Table, MOVED};
use crate::moved_numbers::{self, Owners};

/// The snapshot format this build writes and reads.
pub const FORMAT: &str = "mc-agent-data-session/1";

/// Why a row was left out of a snapshot: the publication's first turn
/// never committed, so it has no facts to carry.
pub const UNCOMMITTED_PUBLICATION: &str = "uncommitted_publication";
/// Why a row was left out of a snapshot: a reference it requires names a
/// row the move does not carry.
pub const DANGLING_REFERENCE: &str = "dangling_reference";

/// A fact's logical states a body may carry. A waiting fact reads
/// `retryable`; `in_flight` is a second-turn send's and never travels,
/// because `prepare` refuses while a send holds one of the session's facts.
const FACT_STATES: &[&str] = &["retryable", "applied", "covered", "decided_pending"];

/// The snapshot header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Header {
    /// [`FORMAT`].
    pub format: String,
    pub runner: String,
    pub harness: String,
    pub session: String,
    /// The project id of the session's project link, when it has one.
    pub project: Option<String>,
    /// The `mc.db` schema version the rows were read at.
    pub schema_version: i64,
    /// The number of rows the body holds, per moved table.
    pub rows: BTreeMap<String, u64>,
    /// Rows left out on purpose, per reason. The receiver reports them in
    /// its `import` reply, the only place the contract has for them.
    pub dropped: BTreeMap<String, u64>,
    /// The SHA-256 of the body, lowercase hex.
    pub body_sha256: String,
}

/// A session's moved rows as the body carries them: per moved table, in
/// [`MOVED`] order, its rows in body order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rows {
    pub tables: Vec<Vec<Map<String, Value>>>,
    /// Rows left out on purpose, per reason.
    pub dropped: BTreeMap<String, u64>,
}

impl Rows {
    /// The rows of the moved table named `name`.
    pub fn table(&self, name: &str) -> &[Map<String, Value>] {
        MOVED
            .iter()
            .position(|table| table.name == name)
            .and_then(|index| self.tables.get(index))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// How many rows the body holds.
    pub fn count(&self) -> u64 {
        self.tables.iter().map(|rows| rows.len() as u64).sum()
    }

    /// The body: one line per row, each the canonical JSON of
    /// `[table, row]` and a newline.
    pub fn body(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for (table, rows) in MOVED.iter().zip(&self.tables) {
            for row in rows {
                body.extend(line(table.name, row));
                body.push(b'\n');
            }
        }
        body
    }

    /// A comparison digest, separate from the byte-exact digest in the wire
    /// header. Hash it a row at a time instead of materializing another body.
    pub(crate) fn baseline(&self, form: BaselineForm) -> String {
        let mut digest = Sha256::new();
        for (table, rows) in MOVED.iter().zip(&self.tables) {
            for row in rows {
                form.hash_row(&mut digest, table.name, row);
            }
        }
        form.finish(digest)
    }
}

/// Whether the store gained `table` after `version`, so that a snapshot read
/// at `version` doesn't know it.
pub(super) fn added_after(table: &Table, version: i64) -> bool {
    table.name == moved_numbers::TABLE && version < moved_numbers::SINCE
}

fn line(table: &str, row: &Map<String, Value>) -> Vec<u8> {
    serde_jcs::to_vec(&(table, row)).expect("a row of text, integers and nulls serializes")
}

const PROJECT_NEUTRAL: &str = "project-neutral-v1:";
const PROJECT_SLOT: &str = "<project>";

#[derive(Clone, Copy)]
pub(crate) enum BaselineForm {
    Raw,
    ProjectNeutral,
}

impl BaselineForm {
    pub(crate) fn of_saved(baseline: Option<&str>) -> Self {
        if baseline.is_some_and(|digest| digest.starts_with(PROJECT_NEUTRAL)) {
            Self::ProjectNeutral
        } else {
            Self::Raw
        }
    }

    fn hash_row(self, digest: &mut Sha256, table: &str, row: &Map<String, Value>) {
        use crate::legacy_projects::PROJECT_COLUMNS;
        if table == moved_numbers::TABLE {
            return;
        }
        let encoded = if matches!(self, Self::ProjectNeutral)
            && PROJECT_COLUMNS
                .iter()
                .any(|column| row.contains_key(*column))
        {
            let mut row = row.clone();
            for column in PROJECT_COLUMNS {
                if let Some(value) = row.get_mut(*column) {
                    *value = Value::String(PROJECT_SLOT.to_owned());
                }
            }
            if table == "memory_stage_attempts" {
                if let Some(value) = row.get_mut("stage_key") {
                    if let Some(key) = value.as_str().and_then(neutral_stage_key) {
                        *value = Value::String(key);
                    }
                }
            }
            line(table, &row)
        } else {
            line(table, row)
        };
        digest.update(encoded);
        digest.update(b"\n");
    }

    fn finish(self, digest: Sha256) -> String {
        let prefix = match self {
            Self::Raw => "",
            Self::ProjectNeutral => PROJECT_NEUTRAL,
        };
        format!("{prefix}{:x}", digest.finalize())
    }
}

/// A first-turn key stores the project separately from its publication,
/// attempt number and stage. Do not ignore changes to any other spelling.
fn neutral_stage_key(key: &str) -> Option<String> {
    let fields = serde_json::from_str::<(String, String, i64, String)>(key).ok()?;
    if fields.3 != "turn_one" || serde_json::to_string(&fields).ok()?.as_str() != key {
        return None;
    }
    serde_json::to_string(&(PROJECT_SLOT, fields.1, fields.2, fields.3)).ok()
}

/// Export compares against the bytes from prepare, not a second store
/// read. The wire digest has already been checked before this is called.
pub(crate) fn export_baseline(bytes: &[u8]) -> Result<String, String> {
    let size = bytes.get(..4).ok_or("missing snapshot header length")?;
    let size = u32::from_be_bytes(size.try_into().expect("four bytes")) as usize;
    let body = bytes
        .get(
            4usize
                .checked_add(size)
                .ok_or("snapshot header too large")?..,
        )
        .ok_or("missing snapshot body")?;
    let form = BaselineForm::ProjectNeutral;
    let mut digest = Sha256::new();
    for raw in body.split_inclusive(|byte| *byte == b'\n') {
        let (table, row): (String, Map<String, Value>) =
            serde_json::from_slice(raw).map_err(|error| error.to_string())?;
        form.hash_row(&mut digest, &table, &row);
    }
    Ok(form.finish(digest))
}

/// An encoded snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct Encoded {
    pub bytes: Vec<u8>,
    pub header: Header,
}

const MAX_EXACT_INTEGER: i64 = 9_007_199_254_740_991;

#[derive(Debug)]
pub(crate) enum ReadError {
    InexactInteger {
        table: &'static str,
        column: &'static str,
    },
    /// A harness switch gave this name's history to the chat that went on from
    /// it, so nothing under this name can be exported.
    LeftBySwitch {
        harness: String,
        session: String,
    },
    Store(String),
    Sqlite(rusqlite::Error),
}

/// The refusal code of [`ReadError::LeftBySwitch`], and of an install over
/// such a name. The contract's code for a chat whose earlier history a copy
/// would miss: movers know it and don't try again.
pub(crate) const SEALED_HISTORY: &str = "sealed_history_not_carried";

/// Whether a harness switch left the name `harness`/`session`: the message
/// index under it belongs to the chat that went on. An archive of the name
/// would hold nothing of that chat, and a restore over it would delete the
/// chat's index.
///
/// A chat that only keeps its index under an earlier name is not refused. A
/// snapshot never carries the index: every receiver reads it again from the
/// runner, closed messages included, and stores it under the name that the
/// chat has there.
pub(super) fn left_by_switch(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<bool> {
    use crate::storage_name::{storage_of, store_has_names};
    // A snapshot can also be read from a store of an earlier schema.
    Ok(store_has_names(conn)? && storage_of(conn, harness, session)?.is_none())
}

fn refuse_left(conn: &Connection, session: &SessionRef) -> Result<(), ReadError> {
    if left_by_switch(conn, &session.harness, &session.session)
        .map_err(|error| error.to_string())?
    {
        return Err(ReadError::LeftBySwitch {
            harness: session.harness.clone(),
            session: session.session.clone(),
        });
    }
    Ok(())
}

impl From<String> for ReadError {
    fn from(error: String) -> Self {
        Self::Store(error)
    }
}

impl From<rusqlite::Error> for ReadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InexactInteger { table, column } => {
                write!(
                    out,
                    "{table}.{column} holds an integer that cannot be carried exactly"
                )
            }
            Self::LeftBySwitch { harness, session } => write!(
                out,
                "chat {harness}/{session} switched harness and goes on under another name; it can't be archived or moved to another computer under this one"
            ),
            Self::Store(error) => out.write_str(error),
            Self::Sqlite(error) => error.fmt(out),
        }
    }
}

/// A preflight for all refs, in one read transaction. Use the same row
/// reader as the writer, but do not build a body or reserve any facts.
pub(super) fn check_exportable(
    conn: &mut Connection,
    sessions: &[SessionRef],
) -> Result<(), ReadError> {
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    for session in sessions {
        refuse_left(&tx, session)?;
        visit_rows(
            &tx,
            &session.harness,
            &session.session,
            None,
            None,
            |_, _| {},
        )?;
    }
    tx.finish().map_err(|error| error.to_string())?;
    Ok(())
}

/// Read the session's moved rows and the store's schema version in one read
/// transaction, and encode them.
pub fn read(conn: &mut Connection, session: &SessionRef) -> Result<Encoded, String> {
    read_checked(conn, session, &Owners::default()).map_err(|error| error.to_string())
}

pub(super) fn read_checked(
    conn: &mut Connection,
    session: &SessionRef,
    owners: &Owners,
) -> Result<Encoded, ReadError> {
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    let version = crate::context_db::live_schema_version(&tx).map_err(|error| error.to_string())?;
    // A chat a retire is deleting or deleted is never exported: it would
    // travel without its owner and come back to life on another computer.
    if crate::retire::rows::closed_chat(&tx, &session.session).map_err(|error| error.to_string())? {
        return Err(format!(
            "chat {} belonged to a retired agent and its data is deleted on this computer",
            session.session
        )
        .into());
    }
    refuse_left(&tx, session)?;
    let numbers = (version >= moved_numbers::SINCE).then_some(owners);
    let rows = checked_rows(&tx, &session.harness, &session.session, numbers)?;
    tx.finish().map_err(|error| error.to_string())?;
    Ok(encode(
        session,
        super::formats::wire_version_for_store(version),
        &rows,
    ))
}

/// Encode rows read for `session` at schema `version`, without the tables
/// that version doesn't have.
pub fn encode(session: &SessionRef, version: i64, rows: &Rows) -> Encoded {
    let known = |table: &Table| !added_after(table, version);
    let mut rows = rows.clone();
    for (table, rows) in MOVED.iter().zip(&mut rows.tables) {
        if !known(table) {
            rows.clear();
        }
    }
    let body = rows.body();
    let header = Header {
        format: FORMAT.to_owned(),
        runner: session.runner.clone(),
        harness: session.harness.clone(),
        session: session.session.clone(),
        project: rows
            .table("session_projects")
            .first()
            .and_then(|row| row.get("project_path"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        schema_version: version,
        rows: MOVED
            .iter()
            .zip(&rows.tables)
            .filter(|(table, _)| known(table))
            .map(|(table, rows)| (table.name.to_owned(), rows.len() as u64))
            .collect(),
        dropped: rows.dropped.clone(),
        body_sha256: sha256_hex(&body),
    };
    let header_bytes = serde_jcs::to_vec(&header).expect("the header serializes");
    let mut bytes = Vec::with_capacity(4 + header_bytes.len() + body.len());
    bytes.extend((header_bytes.len() as u32).to_be_bytes());
    bytes.extend(header_bytes);
    bytes.extend(body);
    Encoded { bytes, header }
}

/// A session's local rows, as a receiver compares them with a baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    /// The SHA-256 of the body encoded from the rows, lowercase hex.
    pub digest: String,
    /// How many rows the body holds.
    pub rows: u64,
}

/// The fingerprint of the session's current rows. Run it inside a read
/// transaction when it must agree with another read.
pub fn fingerprint(conn: &Connection, harness: &str, session: &str) -> Result<Fingerprint, String> {
    fingerprint_for(conn, harness, session, BaselineForm::Raw)
}

pub(crate) fn fingerprint_for(
    conn: &Connection,
    harness: &str,
    session: &str,
    form: BaselineForm,
) -> Result<Fingerprint, String> {
    let mut digest = Sha256::new();
    let mut rows = 0;
    visit_rows(conn, harness, session, None, None, |index, row| {
        rows += 1;
        form.hash_row(&mut digest, MOVED[index].name, &row);
    })
    .map_err(|error| error.to_string())?;
    Ok(Fingerprint {
        digest: form.finish(digest),
        rows,
    })
}

/// What a receiver holds for a session an incoming snapshot would replace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Local {
    pub fingerprint: Fingerprint,
    /// Rows outside the session's selection holding a key the install
    /// would insert ([`colliding`]).
    pub colliding: u64,
}

impl Local {
    /// Whether the receiver holds anything for the session: rows in its
    /// selection, or rows the install would collide with.
    pub fn any(&self) -> bool {
        self.fingerprint.rows > 0 || self.colliding > 0
    }
}

/// The session's fingerprint and its colliding rows for `incoming`, in one
/// read transaction.
#[cfg(test)]
pub(crate) fn local(
    conn: &mut Connection,
    incoming: &Snapshot,
    replacing_publications: bool,
    form: BaselineForm,
) -> Result<Local, String> {
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    let local = local_on(&tx, incoming, replacing_publications, form)?;
    tx.finish().map_err(|error| error.to_string())?;
    Ok(local)
}

/// [`local`], read on `conn` inside whatever transaction it has open.
pub(crate) fn local_on(
    conn: &Connection,
    incoming: &Snapshot,
    replacing_publications: bool,
    form: BaselineForm,
) -> Result<Local, String> {
    let harness = &incoming.header.harness;
    let session = &incoming.header.session;
    Ok(Local {
        fingerprint: fingerprint_for(conn, harness, session, form)?,
        colliding: colliding(conn, incoming, replacing_publications)?,
    })
}

/// Rows outside the session's selection that hold a key `incoming`'s
/// install would insert. They count as local rows: the install never
/// touches them, so a move must not go ahead over them.
///
/// - `compartments` and `compartment_score_selections` are unique on the
///   session id and a sequence without the harness, so another harness's
///   rows under the same session id collide.
/// - A publication id is unique across the machine, and so is the stage
///   key of its first turn, which embeds it.
fn colliding(
    conn: &Connection,
    incoming: &Snapshot,
    replacing_publications: bool,
) -> Result<u64, String> {
    let harness = incoming.header.harness.as_str();
    let session = incoming.header.session.as_str();
    let mut found = 0;
    let sequences = |name: &str| -> HashSet<i64> {
        incoming
            .rows
            .table(name)
            .iter()
            .filter_map(|row| row.get("sequence").and_then(Value::as_i64))
            .collect()
    };
    let compartments = sequences("compartments");
    if !compartments.is_empty() {
        found += count_in(
            conn,
            "SELECT sequence FROM compartments WHERE session_id = ?1 AND harness <> ?2",
            session,
            harness,
            &compartments,
        )?;
    }
    let selections = sequences("compartment_score_selections");
    if !selections.is_empty() {
        found += count_in(
            conn,
            "SELECT sequence FROM compartment_score_selections
             WHERE session_id = ?1
               AND compartment_id NOT IN (SELECT id FROM compartments WHERE session_id = ?1 AND harness = ?2)",
            session,
            harness,
            &selections,
        )?;
    }
    let publications = if replacing_publications {
        moved::OWNED_PUBLICATIONS.to_owned()
    } else {
        moved::publications()
    };
    let mut present = conn
        .prepare(&format!(
            "SELECT COUNT(*) FROM memory_publications
             WHERE publication_id = ?3 AND publication_id NOT IN ({publications})"
        ))
        .map_err(|error| error.to_string())?;
    for row in incoming.rows.table("memory_publications") {
        if let Some(id) = row.get("publication_id").and_then(Value::as_str) {
            found += present
                .query_row(params![session, harness, id], |row| row.get::<_, i64>(0))
                .map_err(|error| error.to_string())? as u64;
        }
    }
    let replaced_attempt = if replacing_publications {
        format!("publication_id IN ({publications})")
    } else {
        format!("(publication_id IN ({publications}) AND stage = 'turn_one' AND state = 'published' AND session_id = ?1 AND harness = ?2)")
    };
    let mut staged = conn
        .prepare(&format!(
            "SELECT COUNT(*) FROM memory_stage_attempts
             WHERE (stage_key = ?3 OR (publication_id = ?4 AND run_attempt = ?5 AND stage = ?6 AND project_path = ?7))
               AND NOT ({replaced_attempt})"
        ))
        .map_err(|error| error.to_string())?;
    let attempts = incoming.rows.table("memory_stage_attempts");
    let aliases = if attempts.is_empty() {
        Default::default()
    } else {
        crate::legacy_projects::joins::project_aliases(conn)?
    };
    for row in attempts {
        if let Some(key) = row.get("stage_key").and_then(Value::as_str) {
            let project = row["project_path"]
                .as_str()
                .map(|project| aliases.get(project).map_or(project, String::as_str));
            found += staged
                .query_row(
                    params![
                        session,
                        harness,
                        key,
                        row["publication_id"].as_str(),
                        row["run_attempt"].as_i64(),
                        row["stage"].as_str(),
                        project
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|error| error.to_string())? as u64;
        }
    }
    Ok(found)
}

fn count_in(
    conn: &Connection,
    sql: &str,
    session: &str,
    harness: &str,
    wanted: &HashSet<i64>,
) -> Result<u64, String> {
    let mut statement = conn.prepare(sql).map_err(|error| error.to_string())?;
    let sequences: Vec<i64> = statement
        .query_map(params![session, harness], |row| row.get(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|error| error.to_string())?;
    Ok(sequences
        .iter()
        .filter(|sequence| wanted.contains(sequence))
        .count() as u64)
}

/// The SQL that selects a table's rows of the session, on `?1` (session id)
/// and `?2` (harness).
pub(crate) fn scope_sql(scope: Scope) -> String {
    match scope {
        Scope::Session("") => "session_id = ?1 AND harness = ?2".to_owned(),
        Scope::Session(filter) => format!("session_id = ?1 AND harness = ?2 AND {filter}"),
        Scope::Compartment => {
            "compartment_id IN (SELECT id FROM compartments WHERE session_id = ?1 AND harness = ?2)"
                .to_owned()
        }
        Scope::Publication(filter) => {
            let publications = moved::publications();
            if filter.is_empty() {
                format!("publication_id IN ({publications})")
            } else {
                format!("publication_id IN ({publications}) AND {filter}")
            }
        }
        Scope::PublicationFact => format!(
            "fact_id IN (SELECT id FROM memory_pending_facts WHERE publication_id IN ({}))",
            moved::publications()
        ),
    }
}

/// [`scope_sql`] for moved table `table`. A row of a summary that carries
/// its session id too is found by it first: it is the same as its
/// summary's, and those tables' indexes lead with it, so the session's rows
/// are found without reading every session's.
pub(crate) fn table_scope_sql(table: &moved::Table) -> String {
    match table.scope {
        Scope::Compartment if table.column("session_id").is_some() => {
            format!("session_id = ?1 AND {}", scope_sql(table.scope))
        }
        scope => scope_sql(scope),
    }
}

/// The columns of `table` here, for a copy from another store of the same
/// schema version: a store that an upgrade extended can hold them in another
/// order than one that was made new.
pub(crate) fn columns_of(conn: &Connection, table: &str) -> rusqlite::Result<String> {
    Ok(conn
        .prepare_cached("SELECT name FROM pragma_table_info(?1, 'main') ORDER BY cid")?
        .query_map([table], |row| row.get::<_, String>(0))?
        .map(|column| column.map(|column| quoted(&column)))
        .collect::<rusqlite::Result<Vec<_>>>()?
        .join(", "))
}

pub(crate) fn quoted(name: &str) -> String {
    crate::move_batches::quoted(name)
}

/// A row id, as references hold it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Id {
    Integer(i64),
    Text(String),
}

fn id(value: &SqlValue) -> Option<Id> {
    match value {
        SqlValue::Integer(id) => Some(Id::Integer(*id)),
        SqlValue::Text(id) => Some(Id::Text(id.clone())),
        _ => None,
    }
}

/// Whether the snapshot reader reads the column: everything carried, and a
/// fact's reservation, which decides its logical state.
fn read_by_snapshot(mark: Mark) -> bool {
    mark.carried() || mark == Mark::Reassigned(Reassigned::Reservation)
}

/// Whether a row needs the target of a reference, given the row's other
/// stored values.
fn required(table: &Table, required: Required, value_of: impl Fn(&str) -> Option<Value>) -> bool {
    match required {
        Required::Always => true,
        Required::Never => false,
        Required::When { column, value } => {
            debug_assert!(table.column(column).is_some());
            value_of(column).as_ref().and_then(Value::as_str) == Some(value)
        }
    }
}

/// A row's natural key, from its carried values: the one value of a
/// one-column key, an array otherwise.
pub(crate) fn natural_key(table: &Table, row: &Map<String, Value>) -> Value {
    match table.key {
        [column] => row.get(*column).cloned().unwrap_or(Value::Null),
        columns => Value::Array(
            columns
                .iter()
                .map(|column| row.get(*column).cloned().unwrap_or(Value::Null))
                .collect(),
        ),
    }
}

/// The session's moved rows. Tables are read in [`MOVED`] order, so every
/// row is judged after the rows it refers to: a reference whose target the
/// move does not carry is written as null when the row does not require
/// it, and a row whose required reference has no target is left out and
/// counted as a dangling reference.
pub fn read_rows(conn: &Connection, harness: &str, session: &str) -> Result<Rows, String> {
    checked_rows(conn, harness, session, Some(&Owners::default()))
        .map_err(|error| error.to_string())
}

fn checked_rows(
    conn: &Connection,
    harness: &str,
    session: &str,
    numbers: Option<&Owners>,
) -> Result<Rows, ReadError> {
    let mut rows = Rows {
        tables: vec![Vec::new(); MOVED.len()],
        dropped: BTreeMap::new(),
    };
    let uncommitted: i64 = conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM ({})",
                moved::uncommitted_publications()
            ),
            params![session, harness],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if uncommitted > 0 {
        rows.dropped
            .insert(UNCOMMITTED_PUBLICATION.to_owned(), uncommitted as u64);
    }
    let dangling = visit_rows(conn, harness, session, numbers, None, |index, row| {
        rows.tables[index].push(row)
    })?;
    if dangling > 0 {
        rows.dropped.insert(DANGLING_REFERENCE.to_owned(), dangling);
    }
    Ok(rows)
}

/// A restore keeps the same runner, so it needs neither the exported wire
/// envelope nor its destination-specific admission checks. It computes the
/// chat's number meanings from the memories and project notes it kept.
pub(crate) fn read_for_restore(
    conn: &Connection,
    harness: &str,
    session: &str,
    backup_publications: &str,
) -> Result<Rows, ReadError> {
    let mut rows = Rows {
        tables: vec![Vec::new(); MOVED.len()],
        dropped: BTreeMap::new(),
    };
    let dangling = visit_rows(
        conn,
        harness,
        session,
        None,
        Some(backup_publications),
        |index, row| {
            rows.tables[index].push(row);
        },
    )?;
    if dangling > 0 {
        return Err(
            format!("{dangling} rows of {harness}/{session} refer to missing chat data").into(),
        );
    }
    Ok(rows)
}

/// Visit carried rows in wire order without retaining their payloads. An
/// install trial needs the fingerprint of its result, not a second snapshot.
/// `numbers` says whose memories the chat can name, for a snapshot; without
/// it the list of numbers is left out, as from every comparison.
fn visit_rows(
    conn: &Connection,
    harness: &str,
    session: &str,
    numbers: Option<&Owners>,
    backup_publications: Option<&str>,
    mut carry: impl FnMut(usize, Map<String, Value>),
) -> Result<u64, ReadError> {
    let mut dangling = 0;
    // Per referenced table: this machine's id of each carried row, and the
    // natural key the body names that row by.
    let mut keys: HashMap<&str, HashMap<Id, Value>> = HashMap::new();
    for (index, table) in MOVED.iter().enumerate() {
        if table.name == moved_numbers::TABLE {
            if let Some(owners) = numbers {
                let lists = moved_numbers::carried(conn, harness, session, owners)
                    .map_err(|error| error.to_string())?;
                if let Some((memories, notes)) = lists {
                    let row = [("memories", memories), ("notes", notes)]
                        .map(|(name, list)| (name.to_owned(), Value::String(list)));
                    carry(index, row.into_iter().collect());
                }
            }
            continue;
        }
        let columns: Vec<&moved::Column> = table
            .columns
            .iter()
            .filter(|column| read_by_snapshot(column.mark))
            .collect();
        let mut select: Vec<String> = vec![quoted(table.id.unwrap_or("rowid"))];
        select.extend(columns.iter().map(|column| quoted(column.name)));
        let mut scope = table_scope_sql(table);
        let mut args = vec![session, harness];
        if let Some(backup) = backup_publications {
            let omit = match table.scope {
                Scope::Publication(_) => "publication_id NOT IN (SELECT value FROM json_each(?3))",
                Scope::PublicationFact => "fact_id NOT IN (SELECT id FROM memory_pending_facts WHERE publication_id IN (SELECT value FROM json_each(?3)))",
                _ => "",
            };
            if !omit.is_empty() {
                // In-flight second turns cannot finish across the old process's
                // exit. Keep them waiting for a future second turn instead
                // of tying them to the interrupted send.
                scope = scope.replace(
                    &moved::waiting("w"),
                    "w.state IN ('retryable', 'in_flight')",
                );
                scope = format!("({scope}) AND {omit}");
                args.push(backup);
            }
        }
        let sql = format!(
            "SELECT {} FROM {} WHERE {} ORDER BY {}",
            select.join(", "),
            quoted(table.name),
            scope,
            table.order_by
        );
        let mut statement = conn.prepare(&sql)?;
        let stored = statement.query_map(rusqlite::params_from_iter(args), |row| {
            (0..=columns.len()).map(|index| row.get(index)).collect()
        })?;
        let mut rank = 0;
        let mut own = HashMap::new();
        'rows: for values in stored {
            let values: Vec<SqlValue> = values?;
            let value_of = |name: &str| {
                columns
                    .iter()
                    .position(|column| column.name == name)
                    .and_then(|index| plain(&values[index + 1]).ok())
            };
            let mut row = Map::new();
            let mut state = None;
            let mut reservation = None;
            for (column, value) in columns.iter().zip(&values[1..]) {
                match column.mark {
                    Mark::Value => {
                        row.insert(
                            column.name.to_owned(),
                            carried_value(table.name, column.name, value)?,
                        );
                    }
                    Mark::Reference {
                        table: target,
                        required: rule,
                    } => {
                        let found = id(value).and_then(|id| {
                            keys.get(target)
                                .and_then(|targets| targets.get(&id))
                                .cloned()
                        });
                        match found {
                            Some(key) => {
                                row.insert(column.name.to_owned(), key);
                            }
                            None if required(table, rule, value_of) => {
                                dangling += 1;
                                continue 'rows;
                            }
                            None => {
                                row.insert(column.name.to_owned(), Value::Null);
                            }
                        }
                    }
                    Mark::Reassigned(Reassigned::CommitOrder) => {
                        row.insert(
                            column.name.to_owned(),
                            carried_value(table.name, column.name, &SqlValue::Integer(rank + 1))?,
                        );
                    }
                    Mark::Reassigned(Reassigned::FactState) => {
                        state = Some((column.name, value.clone()));
                    }
                    Mark::Reassigned(Reassigned::Reservation) => {
                        reservation = match value {
                            SqlValue::Text(key) => Some(key.clone()),
                            _ => None,
                        };
                    }
                    Mark::Reassigned(_) | Mark::Excluded(_) => {}
                }
            }
            if let Some((name, value)) = state {
                let SqlValue::Text(stored) = value else {
                    return Err(format!("{}.{name} is not text", table.name).into());
                };
                let logical = if moved::is_waiting(&stored, reservation.as_deref())
                    || (backup_publications.is_some() && stored == "in_flight")
                {
                    "retryable".to_owned()
                } else {
                    stored
                };
                row.insert(name.to_owned(), logical.into());
            }
            if table.id.is_some() {
                if let Some(source) = id(&values[0]) {
                    own.insert(source, natural_key(table, &row));
                }
            }
            rank += 1;
            carry(index, row);
        }
        if table.id.is_some() {
            keys.insert(table.name, own);
        }
    }
    Ok(dangling)
}

fn carried_value(
    table: &'static str,
    column: &'static str,
    value: &SqlValue,
) -> Result<Value, ReadError> {
    if matches!(value, SqlValue::Integer(n) if !(-MAX_EXACT_INTEGER..=MAX_EXACT_INTEGER).contains(n))
    {
        return Err(ReadError::InexactInteger { table, column });
    }
    plain(value).map_err(|kind| {
        format!("{table}.{column} holds a {kind} value, which a move cannot carry").into()
    })
}

/// A stored value as the body carries it: text, an integer or null.
fn plain(value: &SqlValue) -> Result<Value, &'static str> {
    match value {
        SqlValue::Null => Ok(Value::Null),
        SqlValue::Integer(number) => Ok((*number).into()),
        SqlValue::Text(text) => Ok(text.clone().into()),
        SqlValue::Real(_) => Err("REAL"),
        SqlValue::Blob(_) => Err("BLOB"),
    }
}

/// A body value as SQLite stores it.
pub(crate) fn stored(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Number(number) => SqlValue::Integer(number.as_i64().expect("decoded integers fit")),
        Value::String(text) => SqlValue::Text(text.clone()),
        other => unreachable!("a decoded body value is text, an integer or null, not {other}"),
    }
}

pub(crate) use crate::byte_text::sha256_hex;

/// A decoded snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub header: Header,
    pub rows: Rows,
}

/// Decode a snapshot and check every row against [`MOVED`]: its columns,
/// the shape of its values, its references (each names a row of the body
/// that comes before it, and a required one is present) and the uniqueness
/// of natural keys. Every refusal names the table, and a caller refuses it
/// as `incompatible_version`: this build cannot install it as it is. The
/// format name is checked here; the schema version is the caller's to
/// compare, with both its build and its live store.
pub fn decode(bytes: &[u8]) -> Result<Snapshot, String> {
    let length = bytes
        .get(..4)
        .ok_or("the snapshot is shorter than its header length")?;
    let length = u32::from_be_bytes(length.try_into().expect("four bytes")) as usize;
    let header_bytes = bytes
        .get(4..4 + length)
        .ok_or("the snapshot is shorter than its header")?;
    let header: Header = serde_json::from_slice(header_bytes)
        .map_err(|error| format!("the snapshot header cannot be read: {error}"))?;
    if header.format != FORMAT {
        return Err(format!(
            "the snapshot format is {:?}; this build reads {FORMAT:?}",
            header.format
        ));
    }
    if serde_jcs::to_vec(&header).map_err(|error| error.to_string())? != header_bytes {
        return Err("the snapshot header is not canonical JSON".to_owned());
    }
    let body = &bytes[4 + length..];
    if sha256_hex(body) != header.body_sha256 {
        return Err("the snapshot body does not match its digest".to_owned());
    }
    let names: Vec<&str> = MOVED.iter().map(|table| table.name).collect();
    // A snapshot from before a table was carried installs with no rows of it.
    let mut sorted: Vec<&str> = MOVED
        .iter()
        .filter(|table| !added_after(table, header.schema_version))
        .map(|table| table.name)
        .collect();
    sorted.sort_unstable();
    if !header.rows.keys().map(String::as_str).eq(sorted) {
        return Err(format!(
            "the snapshot counts rows of tables {:?}; this build moves {names:?}",
            header.rows.keys().collect::<Vec<_>>()
        ));
    }
    if header.dropped.len() > 16 || header.dropped.values().any(|count| *count == 0) {
        return Err("the snapshot's dropped counts are malformed".to_owned());
    }
    let mut rows = Rows {
        tables: vec![Vec::new(); MOVED.len()],
        dropped: header.dropped.clone(),
    };
    let mut keys: HashMap<&str, HashSet<String>> = HashMap::new();
    let mut current = 0;
    if !body.is_empty() && body.last() != Some(&b'\n') {
        return Err("the snapshot body does not end with a newline".to_owned());
    }
    // Every line holds one row; an empty line is malformed.
    let lines: Vec<&[u8]> = body
        .strip_suffix(b"\n")
        .map(|lines| lines.split(|byte| *byte == b'\n').collect())
        .unwrap_or_default();
    for line in lines {
        let (name, row): (String, Map<String, Value>) = serde_json::from_slice(line)
            .map_err(|error| format!("a snapshot row cannot be read: {error}"))?;
        let index = names
            .iter()
            .position(|known| *known == name)
            .ok_or_else(|| {
                format!("the snapshot carries rows of {name}, which this build does not move")
            })?;
        if index < current {
            return Err(format!("the snapshot's {name} rows are out of order"));
        }
        current = index;
        let table = &MOVED[index];
        check_wire_integers(table, &row)?;
        if self::line(&name, &row) != line {
            return Err(format!("a {name} row is not canonical JSON"));
        }
        check_row(table, &row, rows.tables[index].len(), &keys)?;
        if !table.key.is_empty()
            && !keys
                .entry(table.name)
                .or_default()
                .insert(natural_key(table, &row).to_string())
        {
            return Err(format!(
                "the snapshot carries two {name} rows with key {}",
                natural_key(table, &row)
            ));
        }
        rows.tables[index].push(row);
    }
    for (table, carried) in MOVED.iter().zip(&rows.tables) {
        let counted = header.rows.get(table.name).copied().unwrap_or_default();
        if counted != carried.len() as u64 {
            return Err(format!(
                "the snapshot header counts {} {} rows; the body holds {}",
                counted,
                table.name,
                carried.len()
            ));
        }
    }
    let lists = rows.table(moved_numbers::TABLE);
    if lists.len() > 1 {
        return Err("the snapshot lists the chat's numbers twice".to_owned());
    }
    for list in lists {
        moved_numbers::check_carried(
            list["memories"].as_str(),
            list["notes"].as_str(),
            rows.table("notes").len(),
        )
        .map_err(|error| format!("the snapshot's list of numbers cannot be read: {error}"))?;
    }
    Ok(Snapshot { header, rows })
}

/// Check the number from the file before reserializing to check canonical
/// spelling. A natural key can contain several numeric parts.
fn check_wire_integers(table: &Table, row: &Map<String, Value>) -> Result<(), String> {
    fn outside(value: &Value) -> bool {
        match value {
            Value::Number(number) => number.as_f64().is_some_and(|number| {
                !(-(MAX_EXACT_INTEGER as f64)..=MAX_EXACT_INTEGER as f64).contains(&number)
            }),
            Value::Array(values) => values.iter().any(outside),
            _ => false,
        }
    }
    for column in table.carried() {
        if row.get(column.name).is_some_and(outside) {
            return Err(format!(
                "the file holds a number in {}.{} that cannot have been carried exactly",
                table.name, column.name
            ));
        }
    }
    Ok(())
}

/// Where the last snapshot starts in `stream`, a run of whole snapshots one
/// after the other, as a session's stream on the door holds one per move.
/// A snapshot says how long its header is and how many rows its body has,
/// one line each, so each is skipped without decoding its rows. The stream
/// must hold whole snapshots up to its last byte: a cut ends a stream right
/// after the snapshot its `prepare` appended.
pub fn last_in_stream(stream: &[u8]) -> Result<usize, String> {
    let mut at = 0;
    loop {
        let start = at;
        let length = stream
            .get(at..at + 4)
            .ok_or("the stream ends inside a snapshot's header length")?;
        let length = u32::from_be_bytes(length.try_into().expect("four bytes")) as usize;
        let header = stream
            .get(at + 4..at + 4 + length)
            .ok_or("the stream ends inside a snapshot's header")?;
        // Only the row counts are read here, so an earlier move's snapshot
        // of another version is skipped as long as it counts its rows.
        let (_, lines) = stream_header(header)?;
        at += 4 + length;
        for _ in 0..lines {
            let end = stream[at..]
                .iter()
                .position(|byte| *byte == b'\n')
                .ok_or("the stream ends inside a snapshot's body")?;
            at += end + 1;
        }
        if at == stream.len() {
            return Ok(start);
        }
    }
}

fn stream_header(bytes: &[u8]) -> Result<(Value, u64), String> {
    let header: Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("a snapshot header in the stream cannot be read: {error}"))?;
    let lines = header
        .get("rows")
        .and_then(Value::as_object)
        .ok_or("a snapshot header in the stream counts no rows")?
        .values()
        .try_fold(0u64, |sum, count| {
            count
                .as_u64()
                .and_then(|count| sum.checked_add(count))
                .ok_or("a snapshot header in the stream has a malformed row count")
        })?;
    Ok((header, lines))
}

/// Check the snapshots the door already holds as prepare reads back its
/// stream. Keep only a header, not the earlier snapshots' rows or pages.
/// The body digest catches a torn snapshot even if a later append already
/// supplied enough newlines to satisfy its row count.
pub(super) struct StreamBoundaries {
    at: u64,
    start: u64,
    header: Vec<u8>,
    remaining: u64,
    body_digest: Option<(Sha256, String)>,
}

impl StreamBoundaries {
    pub(super) fn new(floor: u64) -> Self {
        Self {
            at: floor,
            start: floor,
            header: Vec::new(),
            remaining: 0,
            body_digest: None,
        }
    }

    pub(super) fn push(&mut self, mut page: &[u8]) -> Result<(), String> {
        while !page.is_empty() {
            if self.remaining == 0 {
                self.take_header(&mut page, 4);
                let Some(length) = self.header.as_slice().first_chunk::<4>() else {
                    break;
                };
                let end = 4usize
                    .checked_add(u32::from_be_bytes(*length) as usize)
                    .ok_or("a snapshot header in the stream is too long")?;
                self.take_header(&mut page, end);
                if self.header.len() < end {
                    break;
                }
                let (header, rows) = stream_header(&self.header[4..])?;
                // Older formats can still be skipped by their row counts.
                if header.get("format").and_then(Value::as_str) == Some(FORMAT) {
                    let expected = header
                        .get("bodySha256")
                        .and_then(Value::as_str)
                        .ok_or("a snapshot header in the stream has no body digest")?;
                    self.body_digest = Some((Sha256::new(), expected.to_owned()));
                }
                self.remaining = rows;
                self.header.clear();
                if rows == 0 {
                    self.end_snapshot()?;
                    continue;
                }
            }
            let newline = page.iter().position(|byte| *byte == b'\n');
            let take = newline.map_or(page.len(), |end| end + 1);
            if let Some((digest, _)) = self.body_digest.as_mut() {
                digest.update(&page[..take]);
            }
            self.at += take as u64;
            page = &page[take..];
            if newline.is_some() {
                self.remaining -= 1;
                if self.remaining == 0 {
                    self.end_snapshot()?;
                }
            }
        }
        Ok(())
    }

    fn take_header(&mut self, page: &mut &[u8], end: usize) {
        let take = end.saturating_sub(self.header.len()).min(page.len());
        self.header.extend_from_slice(&page[..take]);
        self.at += take as u64;
        *page = &page[take..];
    }

    fn end_snapshot(&mut self) -> Result<(), String> {
        if let Some((digest, expected)) = self.body_digest.take() {
            if format!("{:x}", digest.finalize()) != expected {
                return Err("the snapshot body does not match its digest".into());
            }
        }
        self.start = self.at;
        Ok(())
    }

    pub(super) fn end(&self) -> Result<(), String> {
        if self.at == self.start {
            Ok(())
        } else if self.remaining > 0 {
            Err("the stream ends inside the snapshot's body".into())
        } else {
            Err("the stream ends inside the snapshot's header".into())
        }
    }

    pub(super) fn snapshot_start(&self) -> u64 {
        self.start
    }
}

fn check_row(
    table: &Table,
    row: &Map<String, Value>,
    position: usize,
    keys: &HashMap<&str, HashSet<String>>,
) -> Result<(), String> {
    let name = table.name;
    let expected: Vec<&str> = table.carried().map(|column| column.name).collect();
    let mut found: Vec<&str> = row.keys().map(String::as_str).collect();
    let mut sorted = expected.clone();
    sorted.sort_unstable();
    found.sort_unstable();
    if found != sorted {
        return Err(format!(
            "a {name} row carries columns {found:?}; this build moves {expected:?}"
        ));
    }
    for column in table.carried() {
        let value = &row[column.name];
        let shape_ok = match column.mark {
            Mark::Value => is_plain(value),
            Mark::Reference {
                table: target,
                required: rule,
            } => {
                let target = moved::table(target).expect("references name moved tables");
                if value.is_null() {
                    if required(table, rule, |name| row.get(name).cloned()) {
                        return Err(format!(
                            "a {name} row has no {} though its other values require one",
                            column.name
                        ));
                    }
                    true
                } else {
                    if !keys
                        .get(target.name)
                        .is_some_and(|known| known.contains(&value.to_string()))
                    {
                        return Err(format!(
                            "a {name} row's {} names a {} row the snapshot does not carry",
                            column.name, target.name
                        ));
                    }
                    true
                }
            }
            Mark::Reassigned(Reassigned::CommitOrder) => {
                value.as_i64() == Some(position as i64 + 1)
            }
            Mark::Reassigned(Reassigned::FactState) => value
                .as_str()
                .is_some_and(|state| FACT_STATES.contains(&state)),
            Mark::Reassigned(Reassigned::MemoryNumbers | Reassigned::NoteNumbers) => {
                value.is_string()
            }
            Mark::Reassigned(_) | Mark::Excluded(_) => false,
        };
        if !shape_ok {
            return Err(format!(
                "a {name} row's {} holds {value}, which this build cannot install",
                column.name
            ));
        }
    }
    Ok(())
}

fn is_plain(value: &Value) -> bool {
    match value {
        Value::Null | Value::String(_) => true,
        Value::Number(number) => number.as_i64().is_some(),
        _ => false,
    }
}
