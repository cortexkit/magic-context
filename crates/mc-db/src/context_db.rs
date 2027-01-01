//! `mc.db` holds the module's summaries, memories, notes and search index.
//!
//! The module's migrations build on schema 105, the last schema defined by
//! the TypeScript plugin. The foreground owner upgrades from that base or a
//! later module version to [`SCHEMA_VERSION`]. An ahead store is served only
//! when its compatibility mark allows it. The standalone plugin's `context.db`
//! is a different file.
//!
//! A runner-hosted session's rows are keyed by its host (`harness`) and the host's own
//! session id, the same key a standalone plugin uses for that session. Writes
//! are short `BEGIN IMMEDIATE` transactions so other writers aren't held up.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};

use crate::schema_compat::{self, Compatibility};

pub use summary_rows::{detached_summary, ParsedEvent, ValidatedCompartment};

#[path = "context_db_first_turn.rs"]
pub mod first_turn;

#[path = "context_db_join_history.rs"]
pub mod join_history;

#[path = "context_db_message_index.rs"]
pub mod message_index;

#[path = "context_db_summary_rows.rs"]
mod summary_rows;

pub use crate::context_migrations::agent_replica_118::{
    check_rollback_context_118, rollback_context_118,
};
pub use crate::context_migrations::app_move_125::{
    check_rollback_context_125, need_app_move_ledger, rollback_context_125,
};
pub use crate::context_migrations::attempt_indexes_124::{
    check_rollback_context_124, rollback_context_124,
};
pub use crate::context_migrations::cjk_117::{check_rollback_context_117, rollback_context_117};
pub use crate::context_migrations::moved_numbers_122::{
    check_rollback_context_122, rollback_context_122,
};
pub use crate::context_migrations::removal_119::{
    check_rollback_context_119, rollback_context_119,
};
pub use crate::context_migrations::removal_120::{
    check_rollback_context_120, rollback_context_120,
};
pub use crate::context_migrations::retire_114::Fence as RetireFence;
pub use crate::context_migrations::storage_names_121::{
    check_rollback_context_121, rollback_context_121,
};
pub use crate::context_migrations::summary_search_123::{
    check_rollback_context_123, rollback_context_123,
};
pub use crate::context_migrations::summary_words_128::{
    check_rollback_context_128, rollback_context_128,
};
pub use crate::context_migrations::{
    check_rollback_context_113, check_rollback_context_114, check_rollback_context_114_with,
    check_rollback_context_115, check_rollback_context_115_with, check_rollback_context_116,
    rollback_context_113, rollback_context_114, rollback_context_114_with, rollback_context_115,
    rollback_context_115_with, rollback_context_116, store_needed_version,
};
#[cfg(any(test, feature = "test-support"))]
pub use crate::context_migrations::{rewind_126_for_tests, rewind_127_for_tests};
pub use crate::sqlite_checkpoint::open_context as open_connection;

pub const STORAGE_SOURCE: &str =
    include_str!("../../../packages/plugin/src/features/magic-context/storage-db.ts");
pub const MIGRATION_SOURCE: &str =
    include_str!("../../../packages/plugin/src/features/magic-context/migrations.ts");

/// The last schema version the plugin's migrations produced: its
/// `LATEST_SUPPORTED_VERSION`, read from the plugin's source at build time.
pub const PLUGIN_SCHEMA_VERSION: u32 =
    declared_number(STORAGE_SOURCE, "export const LATEST_SUPPORTED_VERSION = ");

/// The schema version this build reads and writes.
pub const SCHEMA_VERSION: u32 = crate::context_migrations::SCHEMA_VERSION;

/// Migration versions at or above this belong to forks of the plugin and do
/// not count toward the schema version.
const FORK_VERSION_FLOOR: u32 = declared_number(
    MIGRATION_SOURCE,
    "export const FORK_MIGRATION_VERSION_FLOOR = ",
);

/// The fresh schema at [`PLUGIN_SCHEMA_VERSION`], generated from the plugin's
/// migration chain. A store ck-mc creates starts from it, then applies the
/// module's own migrations on top.
pub const FRESH_SCHEMA: &str = include_str!("../../mc-module/testdata/context-schema.sql");

#[cfg(test)]
#[path = "context_db_creation_probe.rs"]
mod creation_probe;

#[cfg(test)]
#[path = "context_db_creation_tests.rs"]
mod creation_tests;

/// A fresh schema becomes visible all at once, without a durable commit for
/// each statement. Keep the connection's existing journal and sync settings.
fn initialize_fresh_schema(connection: &mut Connection, schema: &str) -> rusqlite::Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(schema)?;
    transaction.commit()
}

#[cfg(test)]
fn initialize_schema_statement_by_statement(
    connection: &Connection,
    schema: &str,
) -> rusqlite::Result<()> {
    connection.execute_batch(schema)
}

/// A numeric literal declared in TypeScript source, read at compile time so
/// an installed binary needs no TypeScript files.
const fn declared_number(source: &str, declaration: &str) -> u32 {
    let source = source.as_bytes();
    let declaration = declaration.as_bytes();
    let mut offset = 0;
    while offset + declaration.len() < source.len() {
        let mut matched = 0;
        while matched < declaration.len() && source[offset + matched] == declaration[matched] {
            matched += 1;
        }
        if matched == declaration.len() {
            let mut position = offset + matched;
            let mut value = 0;
            let mut digits = 0;
            while position < source.len() {
                let byte = source[position];
                if byte.is_ascii_digit() {
                    value = value * 10 + (byte - b'0') as u32;
                    digits += 1;
                } else if byte != b'_' {
                    break;
                }
                position += 1;
            }
            assert!(digits > 0, "the declaration must be a numeric literal");
            return value;
        }
        offset += 1;
    }
    panic!("declaration not found");
}

/// What a session's summaries are, read without loading them: how many,
/// and the newest one's sequence and last message by ordinal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct NewestCompartment {
    pub count: u64,
    pub sequence: Option<i64>,
    pub end_message: Option<i64>,
}

/// One summary of a stretch of messages, as stored. In nearly every row
/// written since tiers existed, `content` and `p1` hold the same text; they
/// then share one allocation instead of holding two copies of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredCompartment {
    pub sequence: i64,
    /// The first and last message the summary covers, by the runner's
    /// ordinal (counted from 1, as the standalone plugin numbers messages).
    pub start_message: i64,
    pub end_message: i64,
    pub start_message_id: String,
    pub end_message_id: String,
    /// The UTC days (`YYYY-MM-DD`) the first and last message were written.
    /// `mc.db` doesn't store them: the history head looks them up when
    /// it renders a heading anew (`Session::date_summaries`), and every
    /// other reader leaves them empty.
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub title: String,
    /// The most detailed tier, or the whole body of a summary from before
    /// tiers existed. It shares `p1`'s text when the two are equal.
    pub content: Arc<str>,
    /// The four detail tiers, most detailed first; absent for old rows.
    pub p1: Option<Arc<str>>,
    pub p2: Option<String>,
    pub p3: Option<String>,
    pub p4: Option<String>,
    /// How long the summary stays detailed as it ages (1 to 100).
    pub importance: i32,
    pub episode_type: Option<String>,
    /// 1 for a summary from before tiers existed.
    pub legacy: i32,
    pub created_at: i64,
}

/// The summaries a session works with: every row of it that can be decoded.
#[derive(Debug, Default)]
pub struct ReadableSummaries {
    /// Oldest first.
    pub rows: Vec<StoredCompartment>,
    /// The first sequence of rows after the newest of `rows` that cannot be
    /// decoded. The session's next summary takes a sequence they hold, so
    /// storing it has to delete them.
    pub damaged_from: Option<i64>,
}

/// The summaries of a session that its next one replaces: those from the
/// given sequences on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Obsolete {
    /// A revert took these, and their delete failed then.
    pub reverted_from: Option<i64>,
    /// These can't be decoded ([`ReadableSummaries::damaged_from`]).
    pub damaged_from: Option<i64>,
}

/// A project memory, as the summarizer prompt and the history head read it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredMemory {
    pub id: i64,
    pub project_path: String,
    pub category: String,
    pub content: String,
    pub importance: Option<i32>,
    pub status: String,
    pub expires_at: Option<i64>,
    pub superseded_by_memory_id: Option<i64>,
    pub updated_at: i64,
    pub last_seen_at: Option<i64>,
    pub verified_at: Option<i64>,
}

impl From<&ValidatedCompartment> for StoredCompartment {
    fn from(compartment: &ValidatedCompartment) -> Self {
        let (content, p1) = shared_body(compartment.content.clone(), compartment.p1.clone());
        Self {
            sequence: compartment.sequence as i64,
            start_message: compartment.start_message as i64,
            end_message: compartment.end_message as i64,
            start_message_id: compartment.start_message_id.clone(),
            end_message_id: compartment.end_message_id.clone(),
            start_date: None,
            end_date: None,
            title: compartment.title.clone(),
            content,
            p1,
            p2: compartment.p2.clone(),
            p3: compartment.p3.clone(),
            p4: compartment.p4.clone(),
            importance: compartment.importance.unwrap_or(50) as i32,
            episode_type: compartment.episode_type.clone(),
            legacy: i32::from(compartment.p1.as_deref().is_none_or(str::is_empty)),
            created_at: 0,
        }
    }
}

/// A summary's `content` and `p1` as [`StoredCompartment`] holds them: one
/// shared text when they are equal, two otherwise.
fn shared_body(content: String, p1: Option<String>) -> (Arc<str>, Option<Arc<str>>) {
    let content: Arc<str> = content.into();
    let p1 = p1.map(|p1| {
        if *p1 == *content {
            content.clone()
        } else {
            p1.into()
        }
    });
    (content, p1)
}

/// The columns [`compartment_row`] reads, in its order.
pub const COMPARTMENT_COLUMNS: &str =
    "sequence, start_message, end_message, COALESCE(start_message_id, ''),
        COALESCE(end_message_id, ''), title, content, p1, p2, p3, p4,
        importance, episode_type, legacy, created_at";

pub fn compartment_row(row: &rusqlite::Row) -> rusqlite::Result<StoredCompartment> {
    let (content, p1) = shared_body(row.get(6)?, row.get(7)?);
    Ok(StoredCompartment {
        sequence: row.get(0)?,
        start_message: row.get(1)?,
        end_message: row.get(2)?,
        start_message_id: row.get(3)?,
        end_message_id: row.get(4)?,
        start_date: None,
        end_date: None,
        title: row.get(5)?,
        content,
        p1,
        p2: row.get(8)?,
        p3: row.get(9)?,
        p4: row.get(10)?,
        importance: row.get(11)?,
        episode_type: row.get(12)?,
        legacy: row.get(13)?,
        created_at: row.get(14)?,
    })
}

/// Whose notes a call may see and change: the session's own, by harness
/// and host session id, plus its project's smart notes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoteScope {
    pub harness: String,
    pub session: String,
    pub project: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredNote {
    pub id: i64,
    /// `session` or `smart`.
    pub kind: String,
    pub status: String,
    pub content: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub anchor_ordinal: Option<i64>,
    pub surface_condition: Option<String>,
    pub ready_reason: Option<String>,
    pub check_status: Option<String>,
}

const NOTE_COLUMNS: &str =
    "id, type, CASE WHEN status IN ('surfacing', 'surfaced') THEN 'ready' ELSE status END,
    content, created_at, updated_at, anchor_ordinal, surface_condition, ready_reason, check_status";

/// [`ContextDb::add_session_note`] on a connection the caller already has.
pub fn add_session_note_on(
    conn: &Connection,
    scope: &NoteScope,
    content: &str,
    anchor: Option<u64>,
    now_ms: i64,
) -> rusqlite::Result<i64> {
    if let Some(project) = &scope.project {
        crate::memory_levels::require_fact_scope(project)?;
    }
    conn.execute(
        "INSERT INTO notes (type, status, content, session_id, harness, project_path,
                            created_at, updated_at, anchor_ordinal)
         VALUES ('session', 'active', ?1, ?2, ?3, ?4, ?5, ?5, ?6)",
        params![
            content,
            scope.session,
            scope.harness,
            scope.project,
            now_ms,
            anchor.map(|ordinal| ordinal as i64)
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// [`ContextDb::note_in_scope`] on a connection the caller already has.
pub fn note_in_scope_on(
    conn: &Connection,
    id: i64,
    scope: &NoteScope,
) -> rusqlite::Result<Option<StoredNote>> {
    conn.prepare_cached(&format!(
        "SELECT {NOTE_COLUMNS} FROM notes
          WHERE id = ?1 AND ((type = 'session' AND session_id = ?2 AND harness = ?3)
                             OR (type = 'smart' AND project_path IS ?4 AND ?4 IS NOT NULL))"
    ))?
    .query_row(
        params![id, scope.session, scope.harness, scope.project],
        note_row,
    )
    .optional()
}

/// [`ContextDb::dismiss_notes`] in the caller's transaction.
pub fn dismiss_notes_on(
    tx: &Connection,
    ids: &[i64],
    scope: &NoteScope,
    now_ms: i64,
) -> rusqlite::Result<Vec<(i64, bool)>> {
    ids.iter()
        .map(|id| {
            let changed = tx.execute(
                "UPDATE notes SET status = 'dismissed', updated_at = ?2
                 WHERE id = ?1 AND status != 'dismissed'
                   AND ((type = 'session' AND session_id = ?3 AND harness = ?4)
                     OR (type = 'smart' AND project_path = ?5))",
                params![id, now_ms, scope.session, scope.harness, scope.project],
            )?;
            Ok((*id, changed == 1))
        })
        .collect()
}

/// Replace a note's text. False when the scope may not change it.
pub fn update_note_on(
    conn: &Connection,
    id: i64,
    scope: &NoteScope,
    content: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    if note_in_scope_on(conn, id, scope)?.is_none() {
        return Ok(false);
    }
    conn.execute(
        "UPDATE notes SET content = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, content, now_ms],
    )
    .map(|changed| changed == 1)
}

fn note_row(row: &rusqlite::Row) -> rusqlite::Result<StoredNote> {
    Ok(StoredNote {
        id: row.get(0)?,
        kind: row.get(1)?,
        status: row.get(2)?,
        content: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        anchor_ordinal: row.get(6)?,
        surface_condition: row.get(7)?,
        ready_reason: row.get(8)?,
        check_status: row.get(9)?,
    })
}

/// `?, ?, …` for `count` binds.
fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// How long a mc.db statement waits for another process's write lock.
pub const CONTEXT_BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// How a direct agent write enters its transaction. The tool can wait outside
/// SQLite; callers without that retry loop use the connection's usual timeout.
#[derive(Clone, Copy)]
pub enum WriteBegin {
    Wait,
    Try,
}

/// Only a busy BEGIN proves that there was no transaction to replay.
#[derive(Debug)]
pub enum WriteBeginError {
    Busy(rusqlite::Error),
    Other(rusqlite::Error),
}

impl WriteBegin {
    pub fn immediate(self, conn: &mut Connection) -> Result<Transaction<'_>, WriteBeginError> {
        struct RestoreTimeout<'a>(&'a Connection);

        impl Drop for RestoreTimeout<'_> {
            fn drop(&mut self) {
                self.0
                    .busy_timeout(CONTEXT_BUSY_TIMEOUT)
                    .expect("restore the context connection's busy timeout");
            }
        }

        let begun = match self {
            Self::Wait => conn.transaction_with_behavior(TransactionBehavior::Immediate),
            Self::Try => {
                let restore = RestoreTimeout(conn);
                conn.busy_timeout(Duration::ZERO)
                    .map_err(WriteBeginError::Other)?;
                // The caller still lends the connection exclusively. The
                // shared borrow lets the guard restore its timeout even when
                // BEGIN returned a live transaction.
                let begun = Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
                drop(restore);
                begun
            }
        };
        begun.map_err(|error| match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy) => WriteBeginError::Busy(error),
            _ => WriteBeginError::Other(error),
        })
    }
}

/// The same wait for the background writer. It has a thread of its own, so
/// nobody waits with it, and a chat whose batch fails is indexed only when its
/// next message comes: until then search misses the newest ones.
const BACKGROUND_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// A change to rows an app page shows, published by the module's writer
/// that made it. Each is a reload hint: reread this; nothing else changed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Change {
    /// A memory of the owner was added, changed, archived, restored, deleted
    /// or re-ranked; or the owner's pending observations (the person's own
    /// memories) or candidate facts (a project's) changed.
    Memories { level: String, owner: String },
    /// A schedule, the lock or a run of the project changed.
    Dreamer { project: String },
    /// A note of the project changed, in `session` when it is one session's.
    Notes {
        project: String,
        session: Option<cortexkit_role_compaction::read::SessionRef>,
    },
}

impl Change {
    pub fn project_memories(project: &str) -> Self {
        Self::Memories {
            level: "project".into(),
            owner: project.into(),
        }
    }

    pub fn global_memories() -> Self {
        Self::Memories {
            level: "global".into(),
            owner: "self".into(),
        }
    }
}

type ChangeNotifier = Box<dyn Fn(Change) + Send + Sync>;
type MemoryWake = Box<dyn Fn(&str, &str) + Send + Sync>;

pub struct ContextDb {
    pub path: std::path::PathBuf,
    pub found_schema_version: i64,
    connection: Mutex<Connection>,
    /// Project pack reads can finish out of order across different chats.
    /// Order only the project's turn-two releases, not each chat's pack adoption.
    pub turn_two_pack_reads: Mutex<HashMap<String, u64>>,
    /// In-memory startup decision: rewrite only when this build owns the marks.
    /// An unknown or newer epoch forbids rewrites: they spend money and clear marks they cannot restore.
    pub stretch_rewrite_admission: std::sync::OnceLock<bool>,
    /// Where writers say what they changed, for the app reads' watches. Set
    /// once by the module that serves those reads; a store without one (a
    /// test, a tool) tells no one.
    notifier: std::sync::OnceLock<ChangeNotifier>,
    /// Where writers' memory changes become bus wakes. Set once by the
    /// module that publishes them ([`crate::memory_changed`]); a store
    /// without one wakes no one.
    memory_wakes: std::sync::OnceLock<MemoryWake>,
    /// Signalled after each commit that stores a new attribution fact, so
    /// its bus event goes out at once ([`crate::attribution`]). Set once by
    /// the module that publishes those events; a store without one wakes no
    /// one, and its facts wait for the dreamer's minute tick.
    attribution_wake: std::sync::OnceLock<Arc<tokio::sync::Notify>>,
    /// Signalled with every memory change a writer reports, so the replica
    /// task sends it to the user's other computers without waiting for its
    /// next timed round ([`crate::replica::live`]). Set once by that task;
    /// a store without one wakes no one.
    replica_wake: std::sync::OnceLock<Arc<tokio::sync::Notify>>,
    sharing_registry_wake: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    pub join_history: join_history::Observation,
    /// Read-only connections for searches, opened when first needed.
    readers: Arc<readers::Readers>,
    pub message_index: Arc<crate::context_db::message_index::IndexGeneration>,
    pub diagnostics: Arc<crate::log_findings::events::Events>,
    /// The ids of the summary rows already logged as damaged: a session reads
    /// its summaries again after every quiet time.
    damaged_logged: Mutex<BTreeSet<i64>>,
    #[cfg(feature = "context-db-timing")]
    timing: timing::Timing,
    #[cfg(any(test, feature = "test-support"))]
    search_pause: Mutex<Option<SearchPausePoint>>,
}

#[path = "context_db_readers.rs"]
mod readers;

/// A spare search-reader place reserved before sending work to a blocking
/// thread. Dropping it without reading gives the place back.
pub struct SpareSearchReader {
    db: Arc<ContextDb>,
    lease: readers::Lease,
}

impl SpareSearchReader {
    /// Open the connection if needed and run `read` inside its snapshot.
    /// Failure to start the snapshot never falls back to the shared writer.
    pub fn read<T>(
        mut self,
        read: impl FnOnce(&Connection, &mut crate::context_db::message_index::Coverage) -> T,
    ) -> Option<T> {
        self.lease.open_spare(&self.db.path)?;
        let lease = self
            .db
            .begin_search_snapshot(self.lease, readers::Wanted::Live)?;
        Some(
            self.db
                .read_snapshot(lease, |conn, coverage| read(conn, coverage)),
        )
    }
}

#[path = "context_db_damaged_summaries.rs"]
pub mod damaged_summaries;

/// Where a test holds the next search read, inside its read transaction:
/// the read signals `reached`, then waits for `release`.
#[cfg(any(test, feature = "test-support"))]
type SearchPausePoint = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

/// A test's handle on a held search read: `reached` gets a message when the
/// read is held, and a message on `release` (or dropping it) lets it go on.
#[cfg(any(test, feature = "test-support"))]
pub struct SearchPause {
    pub reached: std::sync::mpsc::Receiver<()>,
    pub release: std::sync::mpsc::Sender<()>,
}

/// Start a read transaction and take its snapshot with a first read, which
/// also checks the store is still readable by this build.
fn begin_read(conn: &Connection) -> bool {
    if conn.execute_batch("BEGIN DEFERRED").is_err() {
        return false;
    }
    let current = schema_compatibility(conn).is_ok_and(|(_, status)| status.can_serve());
    if !current {
        let _ = conn.execute_batch("ROLLBACK");
    }
    current
}

/// How many steps of SQLite's virtual machine run between two looks at
/// whether a read has to stop. Reading one row takes several.
const STEPS_BETWEEN_STOP_CHECKS: std::ffi::c_int = 1_000;

/// Run `work` on `conn` and interrupt its SQL as soon as `stop` says so.
/// `stop` must stay true once it is true. `None` when it is true by the time
/// `work` ends: `work` may have skipped a read that was interrupted, so what
/// it returned can be incomplete, and a search cut short must not pass for
/// one that found nothing. The connection has no handler left afterwards,
/// not even when `work` panics, and serves its next user normally.
pub fn interrupt_when<T>(
    conn: &mut Connection,
    stop: impl Fn() -> bool + Clone + Send + 'static,
    work: impl FnOnce(&Connection) -> T,
) -> rusqlite::Result<Option<T>> {
    struct Interruptible<'a>(&'a mut Connection);
    impl Drop for Interruptible<'_> {
        fn drop(&mut self) {
            let _ = self.0.progress_handler(0, None::<fn() -> bool>);
        }
    }

    if stop() {
        return Ok(None);
    }
    conn.progress_handler(STEPS_BETWEEN_STOP_CHECKS, Some(stop.clone()))?;
    let conn = Interruptible(conn);
    let answer = work(conn.0);
    drop(conn);
    Ok((!stop()).then_some(answer))
}

/// End a read transaction; `false` when one is still open.
fn end_read(conn: &Connection) -> bool {
    if conn.execute_batch("COMMIT").is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.is_autocommit()
}

#[cfg(feature = "context-db-timing")]
#[path = "context_db_timing.rs"]
pub mod timing;

/// The schema version a store is at: its newest applied migration below
/// [`FORK_VERSION_FLOOR`]. Numbers at or above that floor are reserved for
/// forks of the plugin, which add their own migrations without changing the
/// schema this build reads, so they don't count. Opening a store compares the
/// result with [`SCHEMA_VERSION`], and a move records it in the snapshot it
/// reads, inside the same read transaction.
pub fn live_schema_version(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations WHERE version < ?1",
        params![FORK_VERSION_FLOOR],
        |row| row.get(0),
    )
}

/// Check whether this build can serve the store without changing it.
pub fn schema_compatibility(conn: &Connection) -> rusqlite::Result<(i64, Compatibility)> {
    let found = live_schema_version(conn)?;
    Ok((
        found,
        schema_compat::compare_for_start(conn, schema_compat::CONTEXT, found, SCHEMA_VERSION)?,
    ))
}

pub(crate) fn read_version(path: &Path) -> io::Result<i64> {
    let wal = sidecar(path, "-wal");
    // A plain read-only connection can create an otherwise absent WAL. Read
    // the main file alone when there is no WAL, but let SQLite read under WAL
    // locking if a writer has opened one in the meantime.
    if !wal.try_exists()? {
        let version =
            crate::sqlite_checkpoint::immutable(path).and_then(|conn| live_schema_version(&conn));
        if !wal.try_exists()? {
            return version.map_err(io::Error::other);
        }
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(io::Error::other)?;
    conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)
        .map_err(io::Error::other)?;
    live_schema_version(&conn).map_err(io::Error::other)
}

pub(crate) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

impl ContextDb {
    /// Open an existing module store, applying any pending module migrations.
    /// Refuses a missing file or a schema this version cannot serve.
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_reporting(path, &|_| ())
    }

    pub fn open_reporting(path: &Path, progress: &dyn Fn(u32)) -> Result<Self, String> {
        let db = Self::open_reporting_typed(path, progress).map_err(|error| error.to_string())?;
        db.opened_for_good().map_err(|error| error.to_string())?;
        Ok(db)
    }

    /// The store turned out to be usable. Until then a log that was there
    /// before stays as it is, see [`crate::sqlite_checkpoint::keep_found_log`].
    pub fn opened_for_good(&self) -> rusqlite::Result<()> {
        self.with_connection(|conn| crate::sqlite_checkpoint::merge_log_at_close(conn))
    }

    /// The start calls [`Self::opened_for_good`] when it has read what it needs.
    pub(crate) fn open_reporting_typed(
        path: &Path,
        progress: &dyn Fn(u32),
    ) -> Result<Self, crate::startup_error::StartupError> {
        Self::open_writable(path, true, false, progress)
    }

    /// Open the exact schema the translated mover expects without migrating
    /// or changing the database's journal mode.
    pub fn open_for_move(path: &Path) -> Result<Self, String> {
        Self::open_writable(path, false, true, &|_| ()).map_err(|error| error.to_string())
    }

    /// The background indexer must never change the shared store's mode. Its
    /// foreground owner establishes WAL first; a legacy mode stays retryable.
    pub fn open_background(path: &Path) -> Result<Self, String> {
        let db =
            Self::open_writable(path, false, false, &|_| ()).map_err(|error| error.to_string())?;
        db.with_connection(|conn| {
            conn.busy_timeout(BACKGROUND_BUSY_TIMEOUT)
                .map_err(|error| error.to_string())
        })?;
        Ok(db)
    }

    fn open_writable(
        path: &Path,
        establish_wal: bool,
        offline_move: bool,
        progress: &dyn Fn(u32),
    ) -> Result<Self, crate::startup_error::StartupError> {
        use crate::startup_error::StoreFile;
        let with_path = |error| {
            StoreFile::Context.sqlite(error, |error| format!("mc.db {}: {error}", path.display()))
        };
        let sqlite = |error| StoreFile::Context.sqlite(error, |error| error.to_string());
        let connection = crate::sqlite_checkpoint::open_context(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(with_path)?;
        // Overwrite whatever a write removes. A text can leave a row long
        // before a person deletes it for good, for example once the outbox row
        // of its memory was sent, and that delete can't find the copy any more.
        connection
            .pragma_update(None, "secure_delete", 1)
            .map_err(with_path)?;
        if establish_wal {
            crate::sqlite_checkpoint::keep_found_log(&connection).map_err(with_path)?;
        }
        // Wait briefly for an ordinary write lock so a collision doesn't fail
        // a summary or memory save, without holding the shared executor thread
        // for longer than that if a writer is stuck.
        connection
            .busy_timeout(CONTEXT_BUSY_TIMEOUT)
            .map_err(sqlite)?;
        let mut connection = connection;
        #[cfg(any(test, feature = "test-support"))]
        if establish_wal {
            connection = test_open_hooks::attach_on_open(connection, path);
        }
        let mut found = live_schema_version(&connection).map_err(with_path)?;
        let ahead_usable = !offline_move
            && schema_compat::compare_for_start(
                &connection,
                schema_compat::CONTEXT,
                found,
                SCHEMA_VERSION,
            )
            .map_err(with_path)?
                == Compatibility::AheadUsable;
        // Only the foreground owner migrates; the background indexer waits
        // for it and retries.
        if establish_wal && !ahead_usable && found != i64::from(SCHEMA_VERSION) {
            found = crate::context_migrations::upgrade_reporting(&mut connection, found, progress)
                .map_err(|error| {
                    error.describe(|message| format!("mc.db {}: {message}", path.display()))
                })?;
        }
        if !ahead_usable && found != i64::from(SCHEMA_VERSION) {
            if offline_move && found < i64::from(SCHEMA_VERSION) {
                return Err(format!("move_store_version_mismatch: mc.db {} is at schema version {found}; required {SCHEMA_VERSION}; start the module once on this build before moving", path.display()).into());
            }
            return Err(format!(
                "mc.db {} is at schema version {found}; this ck-mc reads version {SCHEMA_VERSION}",
                path.display()
            )
            .into());
        }
        let current_mode =
            || connection.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0));
        let mut mode = current_mode().map_err(with_path)?;
        if establish_wal && !mode.eq_ignore_ascii_case("wal") {
            let switch = || {
                connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
            };
            let first = switch();
            let outcome = if first
                .as_ref()
                .is_ok_and(|mode| mode.eq_ignore_ascii_case("wal"))
            {
                first
            } else {
                // Startup can wait longer than an individual notice write.
                // A legacy rollback-journal reader may hold the exclusive
                // switch lock, but must not prevent ck-mc from starting.
                connection
                    .busy_timeout(Duration::from_secs(2))
                    .map_err(sqlite)?;
                let retry = switch();
                connection
                    .busy_timeout(CONTEXT_BUSY_TIMEOUT)
                    .map_err(sqlite)?;
                retry
            };
            match outcome {
                Ok(selected) => {
                    mode = selected;
                    if !mode.eq_ignore_ascii_case("wal") {
                        tracing::warn!(
                            path = %path.display(),
                            %mode,
                            "ck-mc: mc.db: WAL switch deferred; continuing in the current mode"
                        );
                    }
                }
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    %mode,
                    %error,
                    "ck-mc: mc.db: WAL switch deferred; continuing in the current mode"
                ),
            }
        }
        if !mode.eq_ignore_ascii_case("wal") && !establish_wal && !offline_move {
            return Err(
                format!("context_wal_required: {} is in {mode} mode", path.display()).into(),
            );
        }
        // Match the standalone plugin: WAL remains crash-consistent without
        // syncing each commit; a power failure may lose the latest commits.
        // Never apply this durability policy to a rollback-journal database.
        if mode.eq_ignore_ascii_case("wal") {
            connection
                .execute_batch("PRAGMA synchronous=NORMAL;")
                .map_err(sqlite)?;
        }
        let db = Self::from_connection(path, connection, found).map_err(sqlite)?;
        if establish_wal && ahead_usable {
            schema_compat::log_ahead("mc.db", SCHEMA_VERSION, found);
        }
        Ok(db)
    }

    fn from_connection(
        path: &Path,
        connection: Connection,
        found_schema_version: i64,
    ) -> rusqlite::Result<Self> {
        crate::memory_profile::visibility::install_sql(&connection)?;
        #[cfg(feature = "context-db-timing")]
        let (connection, timing) = {
            let mut connection = connection;
            let timing = timing::Timing::install(&mut connection)?;
            (connection, timing)
        };
        #[cfg(any(test, feature = "test-support"))]
        crate::metadata_keys::test_guard::install(&connection);
        Ok(Self {
            path: path.to_owned(),
            found_schema_version,
            connection: Mutex::new(connection),
            turn_two_pack_reads: Mutex::default(),
            notifier: std::sync::OnceLock::new(),
            stretch_rewrite_admission: std::sync::OnceLock::new(),
            memory_wakes: std::sync::OnceLock::new(),
            attribution_wake: std::sync::OnceLock::new(),
            replica_wake: std::sync::OnceLock::new(),
            sharing_registry_wake: std::sync::OnceLock::new(),
            join_history: Default::default(),
            readers: Arc::default(),
            message_index: Arc::default(),
            diagnostics: Arc::default(),
            damaged_logged: Mutex::default(),
            #[cfg(feature = "context-db-timing")]
            timing,
            #[cfg(any(test, feature = "test-support"))]
            search_pause: Mutex::new(None),
        })
    }

    /// An in-memory store at [`SCHEMA_VERSION`]: the plugin's fresh schema
    /// with the module's migrations applied, as a migrated store has it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fresh_in_memory() -> Connection {
        let connection = Self::in_memory_connection().expect("in-memory store");
        crate::memory_profile::visibility::install_sql(&connection).expect("memory visibility");
        crate::metadata_keys::test_guard::install(&connection);
        connection
    }

    fn in_memory_connection() -> Result<Connection, String> {
        let mut connection = Connection::open_in_memory().map_err(|error| error.to_string())?;
        crate::cjk::register(&connection).map_err(|error| error.to_string())?;
        initialize_fresh_schema(&mut connection, &FRESH_SCHEMA.replace(":applied_at", "0"))
            .map_err(|error| error.to_string())?;
        crate::context_migrations::upgrade(&mut connection, i64::from(PLUGIN_SCHEMA_VERSION))?;
        Ok(connection)
    }

    /// A disposable store for bench publications, with no app or bus writers.
    pub fn in_memory_lab() -> Result<Self, String> {
        Self::from_connection(
            Path::new(":memory:"),
            Self::in_memory_connection()?,
            i64::from(SCHEMA_VERSION),
        )
        .map_err(|error| error.to_string())
    }

    /// Create the store on a machine that has none, then open it. The schema
    /// is written to a temporary file next to `path` and linked into place
    /// only when complete, so a crash never leaves a half-made store, and a
    /// store another process created meanwhile is never replaced.
    pub fn create(path: &Path) -> Result<Self, String> {
        let db = Self::create_typed(path).map_err(|error| error.to_string())?;
        db.opened_for_good().map_err(|error| error.to_string())?;
        Ok(db)
    }

    pub(crate) fn create_typed(path: &Path) -> Result<Self, crate::startup_error::StartupError> {
        let dir = path
            .parent()
            .ok_or_else(|| format!("{} has no folder", path.display()))?;
        std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        let temp = dir.join(format!("mc.db.creating-{}", std::process::id()));
        let _ = std::fs::remove_file(&temp);
        let written = (|| {
            let mut connection =
                crate::sqlite_checkpoint::open_context(&temp, OpenFlags::default())
                    .map_err(|error| error.to_string())?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or(0);
            initialize_fresh_schema(
                &mut connection,
                &FRESH_SCHEMA.replace(":applied_at", &now.to_string()),
            )
            .map_err(|error| format!("fresh schema: {error}"))?;
            #[cfg(feature = "shared-memories-rollout")]
            crate::shared_store::change_over::first_run(&connection, 0)
                .map_err(|error| format!("fresh store sharing time: {error}"))?;
            Ok(())
        })();
        let linked = written.and_then(|()| {
            std::fs::hard_link(&temp, path).map_err(|error| format!("{}: {error}", path.display()))
        });
        let _ = std::fs::remove_file(&temp);
        // A store another process created first is opened as found.
        if let Err(error) = linked {
            if !path.exists() {
                return Err(error.into());
            }
        }
        Self::open_reporting_typed(path, &|_| ())
    }

    /// Create a store with the fresh schema, for tests and throwaway runs.
    /// Refuses a path that already exists.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_for_tests(path: &Path) -> Result<Self, String> {
        if path.exists() {
            return Err(format!("{} already exists", path.display()));
        }
        let mut connection = crate::sqlite_checkpoint::open_context(path, OpenFlags::default())
            .map_err(|error| error.to_string())?;
        // The snapshot binds the migration time as a named parameter.
        let schema = FRESH_SCHEMA.replace(":applied_at", "0");
        initialize_fresh_schema(&mut connection, &schema)
            .map_err(|error| format!("fresh schema: {error}"))?;
        drop(connection);
        Self::open(path)
    }

    /// Tell `notifier` about every change a writer reports from now on.
    /// Only the first call takes effect.
    pub fn notify(&self, notifier: impl Fn(Change) + Send + Sync + 'static) {
        let _ = self.notifier.set(Box::new(notifier));
    }

    /// Signal `wakes` with every memory change a writer reports from now on.
    /// Only the first call takes effect.
    pub fn wake_on_memory_changes(&self, wakes: impl Fn(&str, &str) + Send + Sync + 'static) {
        let _ = self.memory_wakes.set(Box::new(wakes));
    }

    /// Signal `wake` after every commit that stores a new attribution fact
    /// from now on. Only the first call takes effect.
    pub fn wake_on_attribution_facts(&self, wake: Arc<tokio::sync::Notify>) {
        let _ = self.attribution_wake.set(wake);
    }

    /// A commit stored a new attribution fact: wake its event's publisher.
    pub fn attribution_recorded(&self) {
        if let Some(wake) = self.attribution_wake.get() {
            wake.notify_one();
        }
    }

    /// Signal `wake` with every memory change a writer reports from now on.
    /// Only the first call takes effect.
    pub fn wake_replica_on_memory_changes(&self, wake: Arc<tokio::sync::Notify>) {
        let _ = self.replica_wake.set(wake);
    }

    /// Take over the existing replica's wake after that task has stopped.
    /// The same database may already have registered it during startup.
    pub fn replica_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(self.replica_wake.get_or_init(Default::default))
    }

    /// A committed change can unblock a replica round without editing a memory.
    pub fn wake_replica(&self) {
        if let Some(wake) = self.replica_wake.get() {
            wake.notify_one();
        }
    }

    /// Register the wake that makes the sharing task recheck which projects may leave.
    pub fn wake_on_sharing_registry_changes(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.sharing_registry_wake.set(Box::new(wake));
    }

    /// A committed change affected which project versions may leave this store.
    pub fn sharing_registry_changed(&self) {
        if let Some(wake) = self.sharing_registry_wake.get() {
            wake();
        }
    }

    /// Report a committed change to rows the app reads show. Call it after
    /// the transaction commits, so a reload reads the change. A change to an
    /// owner's memories also wakes other modules over the bus, and the
    /// replica task.
    pub fn changed(&self, change: Change) {
        let project = match &change {
            Change::Memories { level, owner } if level == "project" => Some(owner),
            Change::Notes { project, .. } | Change::Dreamer { project } => Some(project),
            _ => None,
        };
        if project.is_some_and(|id| id == crate::memory_levels::SUMMARY_ONLY_STAGE_KEY) {
            return;
        }
        if let (Change::Memories { level, owner }, Some(wakes)) = (&change, self.memory_wakes.get())
        {
            wakes(level, owner);
        }
        if matches!(&change, Change::Memories { .. }) {
            self.wake_replica();
        }
        if let Some(notifier) = self.notifier.get() {
            notifier(change);
        }
    }

    /// A session's summaries, oldest first.
    pub fn compartments(
        &self,
        harness: &str,
        session: &str,
    ) -> Result<Vec<StoredCompartment>, String> {
        let connection = self.lock();
        Self::read_compartments(&connection, harness, session)
    }

    /// The session's summaries for its worker, which must not stop at one
    /// damaged row: such a row is left out and named once in the log. `Err`
    /// only when the store could not answer.
    pub fn readable_summaries(
        &self,
        harness: &str,
        session: &str,
    ) -> Result<ReadableSummaries, crate::storage_values::StoreFault> {
        let connection = self.lock();
        let mut statement = connection.prepare_cached(&format!(
            "SELECT {COMPARTMENT_COLUMNS}, id
               FROM compartments
              WHERE session_id = ?1 AND harness = ?2
              ORDER BY sequence"
        ))?;
        let mut found = statement.query(params![session, harness])?;
        let mut rows: Vec<StoredCompartment> = Vec::new();
        let mut damaged_from: Option<i64> = None;
        while let Some(row) = found.next()? {
            match compartment_row(row) {
                Ok(summary) => {
                    rows.push(summary);
                    damaged_from = None;
                }
                Err(error) if crate::storage_values::store_failed(&error) => {
                    return Err(error.into())
                }
                Err(error) => {
                    // A sequence that is no number is in no summary's way.
                    damaged_from = damaged_from.or(row.get(0).ok());
                    let id: i64 = row.get("id")?;
                    let mut logged = self.damaged_logged.lock().expect("damaged summaries");
                    if logged.insert(id) {
                        // The error names the column and its type, not the text.
                        tracing::error!(
                            %session,
                            %harness,
                            summary_id = id,
                            %error,
                            "ck-mc: session: a summary can't be decoded; the session goes on without it"
                        );
                    }
                }
            }
        }
        Ok(ReadableSummaries { rows, damaged_from })
    }

    /// How many summaries the session has, and the sequence and last
    /// message (by ordinal) of its newest one: one indexed read, for what a
    /// command preview of a chat not in memory shows without loading every
    /// summary.
    pub fn newest_compartment(
        &self,
        harness: &str,
        session: &str,
    ) -> Result<NewestCompartment, String> {
        Self::newest_compartment_in(&self.lock(), harness, session)
            .map_err(|error| error.to_string())
    }

    /// The same summary counts on a read-only replica connection.
    pub fn newest_compartment_in(
        connection: &Connection,
        harness: &str,
        session: &str,
    ) -> rusqlite::Result<NewestCompartment> {
        connection.query_row(
            "SELECT COUNT(*),
                        (SELECT sequence FROM compartments
                          WHERE session_id = ?1 AND harness = ?2
                          ORDER BY sequence DESC LIMIT 1),
                        (SELECT end_message FROM compartments
                          WHERE session_id = ?1 AND harness = ?2
                          ORDER BY sequence DESC LIMIT 1)
                   FROM compartments
                  WHERE session_id = ?1 AND harness = ?2",
            params![session, harness],
            |row| {
                Ok(NewestCompartment {
                    count: crate::storage_values::read_unsigned(row, 0)?,
                    sequence: row.get(1)?,
                    end_message: row.get(2)?,
                })
            },
        )
    }

    /// Read stored summaries on the caller's connection and transaction.
    pub fn read_compartments(
        connection: &Connection,
        harness: &str,
        session: &str,
    ) -> Result<Vec<StoredCompartment>, String> {
        let mut statement = connection
            .prepare_cached(&format!(
                "SELECT {COMPARTMENT_COLUMNS}
                   FROM compartments
                  WHERE session_id = ?1 AND harness = ?2
                  ORDER BY sequence"
            ))
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![session, harness], compartment_row)
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<_, _>>()
            .map_err(|error| error.to_string())
    }

    /// The session's summaries with these sequence numbers, oldest first;
    /// a sequence the store doesn't hold is left out.
    pub fn compartments_with_sequences(
        &self,
        harness: &str,
        session: &str,
        sequences: &[i64],
    ) -> Result<Vec<StoredCompartment>, String> {
        let connection = self.lock();
        Self::read_compartments_with_sequences(&connection, harness, session, sequences)
    }

    /// [`Self::compartments_with_sequences`] on the caller's connection and
    /// transaction.
    pub fn read_compartments_with_sequences(
        connection: &Connection,
        harness: &str,
        session: &str,
        sequences: &[i64],
    ) -> Result<Vec<StoredCompartment>, String> {
        let mut statement = connection
            .prepare_cached(&format!(
                "SELECT {COMPARTMENT_COLUMNS}
                   FROM compartments
                  WHERE session_id = ?1 AND harness = ?2
                    AND sequence IN (SELECT value FROM json_each(?3))
                  ORDER BY sequence"
            ))
            .map_err(|error| error.to_string())?;
        let sequences = serde_json::to_string(sequences).map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![session, harness, sequences], compartment_row)
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<_, _>>()
            .map_err(|error| error.to_string())
    }

    /// Store validated summaries. Each carries its own sequence number; a
    /// sequence already stored for the session fails the whole append.
    pub fn append_compartments(
        &self,
        harness: &str,
        session: &str,
        compartments: &[ValidatedCompartment],
        now_ms: i64,
    ) -> Result<(), String> {
        self.publish_summaries(
            harness,
            session,
            compartments,
            None,
            &Recall::default(),
            now_ms,
        )
        .map(|_| ())
    }

    /// Store a run's summaries. The run's events and its primer candidate
    /// land in the same transaction ([`Recall`]), and so does the
    /// summarizer's `publication` record: the activity ledger, and the facts
    /// kept as candidates for its second turn ([`first_turn::commit`]), so
    /// summaries never land without the candidates their run found, nor the
    /// other way round. Returns how many candidates landed.
    pub fn publish_summaries(
        &self,
        harness: &str,
        session: &str,
        compartments: &[ValidatedCompartment],
        publication: Option<&first_turn::Publication>,
        recall: &Recall,
        now_ms: i64,
    ) -> Result<usize, String> {
        self.publish_summaries_with_receipt(
            harness,
            session,
            compartments,
            publication,
            recall,
            Obsolete::default(),
            None,
            now_ms,
        )
        .map(|stored| stored.candidates)
        .map_err(|failed| failed.error)
    }

    /// [`Self::publish_summaries`], after deleting the `obsolete` summaries of
    /// the session in the same transaction. Those that can't be decoded are
    /// copied to a file first ([`damaged_summaries`]). Without a copy they
    /// stay, and since a session has each sequence once, new summaries with
    /// their sequences are then not stored.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_summaries_with_receipt(
        &self,
        harness: &str,
        session: &str,
        compartments: &[ValidatedCompartment],
        publication: Option<&first_turn::Publication>,
        recall: &Recall,
        obsolete: Obsolete,
        child: Option<(&cortexkit_role_compaction::read::SessionRef, &str)>,
        now_ms: i64,
    ) -> Result<PublishedSummaries, PublishFailed> {
        let mut connection = self.lock();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((child, fact)) = child {
            if let Some(fence) = crate::side_chats::Fence::stored(&transaction, fact)? {
                if !fence.permits(&transaction, false)? {
                    crate::side_chats::requeue(&transaction, child, now_ms)?;
                    if let Some(publication) = publication {
                        first_turn::supersede(&transaction, &publication.send.stage_key)?;
                    }
                    transaction.commit()?;
                    return Err(PublishFailed {
                        error: "summary input was deleted".into(),
                        fault: PublishFault::InputDeleted,
                    });
                }
            }
        }
        let mut delete_from = obsolete.reverted_from;
        let mut not_copied = None;
        // A revert that reaches further back took the messages of the damaged
        // summaries as well, and nothing it took is kept.
        let damaged_from = obsolete
            .damaged_from
            .filter(|from| delete_from.is_none_or(|reverted| *from < reverted));
        if let Some(from) = damaged_from {
            match damaged_summaries::copy(&transaction, &self.path, harness, session, from) {
                Ok(()) => delete_from = Some(from),
                Err(error) => not_copied = Some(error),
            }
        }
        let withdrawn = delete_from
            .map(|sequence| Self::delete_compartments_in(&transaction, harness, session, sequence))
            .transpose()?
            .unwrap_or_default();
        let mut ids = Vec::with_capacity(compartments.len());
        {
            let mut insert = transaction
                .prepare_cached(
                    "INSERT INTO compartments
                        (session_id, sequence, start_message, end_message, start_message_id,
                         end_message_id, title, content, p1, p2, p3, p4, importance,
                         episode_type, legacy, created_at, harness)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                )?;
            for compartment in compartments.iter() {
                // A summary with tiers is current; one without is the old flat form.
                let legacy = i32::from(compartment.p1.as_deref().is_none_or(str::is_empty));
                let inserted = insert.execute(params![
                    session,
                    compartment.sequence as i64,
                    compartment.start_message as i64,
                    compartment.end_message as i64,
                    compartment.start_message_id,
                    compartment.end_message_id,
                    compartment.title,
                    compartment.content,
                    compartment.p1,
                    compartment.p2,
                    compartment.p3,
                    compartment.p4,
                    compartment.importance.unwrap_or(50) as i64,
                    compartment.episode_type,
                    legacy,
                    now_ms,
                    harness,
                ]);
                if let Err(error) = inserted {
                    let mut failed = PublishFailed::from(error);
                    if let Some(why) = not_copied.filter(|_| failed.fault == PublishFault::Taken) {
                        // The damaged summaries hold the number, and a later
                        // try may be able to copy them.
                        failed.error = why;
                        failed.fault = PublishFault::Passing;
                    }
                    return Err(failed);
                }
                ids.push(transaction.last_insert_rowid());
            }
        }
        let events = store_recall(
            &transaction,
            harness,
            session,
            compartments,
            &ids,
            recall,
            now_ms,
        )?;
        let committed = match publication {
            Some(publication) => {
                let ranges: Vec<(u64, u64)> = compartments
                    .iter()
                    .map(|compartment| (compartment.start_message, compartment.end_message))
                    .collect();
                Some(first_turn::commit(
                    &transaction,
                    publication,
                    &ids,
                    &ranges,
                    now_ms,
                )?)
            }
            None => None,
        };
        transaction.commit()?;
        drop(connection);
        if let Some(error) = not_copied {
            tracing::warn!(
                %session,
                %harness,
                %error,
                "ck-mc: session: a new summary was stored beside damaged ones; they stay in mc.db until they can be copied"
            );
        }
        self.tell_withdrawn(&withdrawn);
        if let Some((publication, committed)) = publication.zip(committed.as_ref()) {
            committed.log_facts(publication);
            first_turn::committed(self, &publication.session, &publication.send.stage_key);
        }
        let candidates = committed.map_or(0, |committed| committed.candidates);
        if let Some(publication) = publication.filter(|publication| {
            candidates > 0 && !crate::memory_levels::is_reserved_project_key(&publication.project)
        }) {
            self.changed(Change::project_memories(&publication.project));
        }
        if !recall.observations.is_empty() {
            self.changed(Change::global_memories());
        }
        Ok(PublishedSummaries {
            ids,
            events,
            candidates,
        })
    }

    /// Run `apply` on the connection, for a caller that manages its own
    /// transaction.
    #[cfg_attr(feature = "context-db-timing", track_caller)]
    pub fn with_connection<T>(&self, apply: impl FnOnce(&mut Connection) -> T) -> T {
        let mut connection = self.lock();
        apply(&mut connection)
    }

    #[cfg(feature = "test-support")]
    pub fn connection_available_for_tests(&self) -> bool {
        self.connection.try_lock().is_ok()
    }

    pub fn stretch_rewrites_allowed(&self) -> bool {
        self.stretch_rewrite_admission.get() == Some(&true)
    }

    pub fn diagnostics_reader(path: &Path) -> Result<Connection, String> {
        // Unlike search, diagnoses must not fall back to the shared writer.
        readers::open(path, Duration::ZERO)
    }

    /// Run `read`, a search's reads, on a read-only connection of its own
    /// (see `context_db_readers.rs`), so a long search never holds the
    /// connection every other call uses. `read` runs inside one read
    /// transaction that starts here, and gets the coverage proof that
    /// belongs to its connection. When no read-only connection can be had,
    /// `read` runs on the shared connection instead, in a read transaction
    /// and with a fresh proof.
    pub fn with_search_reader<T>(
        &self,
        read: impl FnOnce(&Connection, &mut crate::context_db::message_index::Coverage) -> T,
    ) -> T {
        self.with_live_search_reader(readers::Wanted::Live, |conn, coverage| read(conn, coverage))
            .expect("only a search that can be stopped goes unanswered")
    }

    /// Reserve a spare live reader for optional work without waiting or
    /// taking the last live place or a place reserved for the memory keeper.
    pub fn try_spare_search_reader(self: &Arc<Self>) -> Option<SpareSearchReader> {
        let lease = self.readers.try_spare()?;
        Some(SpareSearchReader {
            db: Arc::clone(self),
            lease,
        })
    }

    /// Run `read` on a spare read-only connection, or on the shared one when
    /// none is free or it can't be opened. For a read that can take long on
    /// cold pages, such as thousands of lookups across a large store: it then
    /// doesn't keep every other chat's writes and tools waiting, and it never
    /// waits for a place itself.
    pub fn with_spare_reader<T>(self: &Arc<Self>, read: impl FnOnce(&Connection) -> T) -> T {
        let mut read = Some(read);
        let mut run = |conn: &Connection| (read.take().expect("one connection reads"))(conn);
        self.try_spare_search_reader()
            .and_then(|reader| reader.read(|conn, _| run(conn)))
            .unwrap_or_else(|| self.with_connection(|conn| run(conn)))
    }

    /// [`Self::with_search_reader`] for a search that `stop` can end. Its SQL
    /// is interrupted as soon as `stop` says so, and the connection is free
    /// again; while it still waits for a connection, it gives up its place.
    /// `None` when the search was cut short: that is not an empty result.
    pub fn with_search_reader_until<T>(
        &self,
        stop: impl Fn() -> bool + Clone + Send + 'static,
        read: impl FnOnce(&Connection, &mut crate::context_db::message_index::Coverage) -> T,
    ) -> Option<T> {
        let due = stop.clone();
        self.with_live_search_reader(readers::Wanted::LiveUnless(&due), |conn, coverage| {
            // Setting the handler fails only on a connection this process
            // does not own, which the store never uses.
            interrupt_when(conn, stop, |conn| read(conn, coverage))
                .ok()
                .flatten()
        })
        .flatten()
    }

    /// `None` when `wanted` was over before a connection was free.
    fn with_live_search_reader<T>(
        &self,
        wanted: readers::Wanted<'_>,
        read: impl FnOnce(&mut Connection, &mut crate::context_db::message_index::Coverage) -> T,
    ) -> Option<T> {
        if let Some(lease) = self.search_snapshot(wanted) {
            return Some(self.read_snapshot(lease, read));
        }
        // The shared connection stands in for a reader that can't be opened,
        // not for one that nobody waits for any more.
        if wanted.is_over() {
            return None;
        }
        Some(self.with_connection(|conn| {
            let began = conn.is_autocommit() && conn.execute_batch("BEGIN DEFERRED").is_ok();
            #[cfg(any(test, feature = "test-support"))]
            self.pause_search_read();
            let value = read(
                conn,
                &mut crate::context_db::message_index::Coverage::default(),
            );
            if began {
                end_read(conn);
            }
            value
        }))
    }

    /// Wait until `deadline` for a search reader within the memory keeper's
    /// quota, without falling back to the shared connection. The caller bounds
    /// its SQL separately.
    pub fn with_keeper_search_reader_until<T>(
        &self,
        deadline: Instant,
        read: impl FnOnce(&mut Connection, &mut crate::context_db::message_index::Coverage) -> T,
    ) -> Option<T> {
        let lease = self.search_snapshot(readers::Wanted::Keeper(deadline))?;
        Some(self.read_snapshot(lease, read))
    }

    pub fn keeper_session_started(&self) {
        self.readers.keeper_session_started();
    }

    pub fn keeper_session_stopped(&self) {
        self.readers.keeper_session_stopped();
    }

    fn search_snapshot(&self, wanted: readers::Wanted<'_>) -> Option<readers::Lease> {
        let lease = self.readers.lease(&self.path, wanted)?;
        self.begin_search_snapshot(lease, wanted)
    }

    fn begin_search_snapshot(
        &self,
        mut lease: readers::Lease,
        wanted: readers::Wanted<'_>,
    ) -> Option<readers::Lease> {
        let (conn, coverage) = lease.parts();
        let epoch = self.message_index.owners_epoch();
        let (generation, began) = self
            .message_index
            .snapshot(|| !wanted.is_over() && begin_read(conn));
        if !began {
            // A search that is over says nothing against its connection.
            if !wanted.is_over() {
                lease.discard();
            }
            return None;
        }
        coverage.for_snapshot(generation);
        coverage.remember_owners(&self.message_index, epoch);
        Some(lease)
    }

    fn read_snapshot<T>(
        &self,
        mut lease: readers::Lease,
        read: impl FnOnce(&mut Connection, &mut crate::context_db::message_index::Coverage) -> T,
    ) -> T {
        let (conn, coverage) = lease.parts();
        #[cfg(any(test, feature = "test-support"))]
        self.pause_search_read();
        let value = read(conn, coverage);
        if !end_read(conn) {
            lease.discard();
        }
        value
    }

    /// Hold the next search read until the returned handle releases it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pause_next_search_read(&self) -> SearchPause {
        let (reached_tx, reached) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *self
            .search_pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((reached_tx, release_rx));
        SearchPause { reached, release }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn pause_search_read(&self) {
        let pause = self
            .search_pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some((reached, release)) = pause {
            let _ = reached.send(());
            let _ = release.recv();
        }
    }

    /// Store a session note and return its id.
    pub fn add_session_note(
        &self,
        scope: &NoteScope,
        content: &str,
        anchor: Option<u64>,
        now_ms: i64,
    ) -> Result<i64, String> {
        self.with_connection(|conn| add_session_note_on(conn, scope, content, anchor, now_ms))
            .map_err(|error| error.to_string())
    }

    /// The session's own notes with one of `statuses`.
    pub fn session_notes(
        &self,
        scope: &NoteScope,
        statuses: &[&str],
    ) -> Result<Vec<StoredNote>, String> {
        let sql = format!(
            "SELECT {NOTE_COLUMNS} FROM notes
              WHERE type = 'session' AND session_id = ? AND harness = ? AND status IN ({})",
            placeholders(statuses.len())
        );
        let mut binds: Vec<&dyn rusqlite::ToSql> = vec![&scope.session, &scope.harness];
        binds.extend(statuses.iter().map(|status| status as &dyn rusqlite::ToSql));
        self.notes_where(&sql, &binds)
    }

    /// The project's smart notes with one of `statuses` (standalone sessions
    /// create them; ck-mc only shows and closes them).
    pub fn project_smart_notes(
        &self,
        scope: &NoteScope,
        statuses: &[&str],
    ) -> Result<Vec<StoredNote>, String> {
        let Some(project) = &scope.project else {
            return Ok(Vec::new());
        };
        let wanted: Vec<&str> = statuses
            .iter()
            .flat_map(|status| match *status {
                "ready" => vec!["ready", "surfacing", "surfaced"],
                other => vec![other],
            })
            .collect();
        let sql = format!(
            "SELECT {NOTE_COLUMNS} FROM notes WHERE type = 'smart' AND project_path = ? AND status IN ({})",
            placeholders(wanted.len())
        );
        let mut binds: Vec<&dyn rusqlite::ToSql> = vec![project];
        binds.extend(wanted.iter().map(|status| status as &dyn rusqlite::ToSql));
        self.notes_where(&sql, &binds)
    }

    /// One note, when the scope may see it.
    pub fn note_in_scope(&self, id: i64, scope: &NoteScope) -> Result<Option<StoredNote>, String> {
        note_in_scope_on(&self.lock(), id, scope).map_err(|error| error.to_string())
    }

    /// Dismiss a note the scope may change. False when it is not there or
    /// already dismissed.
    pub fn dismiss_note(&self, id: i64, scope: &NoteScope, now_ms: i64) -> Result<bool, String> {
        self.dismiss_notes(&[id], scope, now_ms)
            .map(|outcomes| outcomes[0].1)
    }

    /// Dismiss the batch in one transaction, so a failed write leaves no
    /// earlier note dismissed. Each update enforces the caller's scope.
    pub fn dismiss_notes(
        &self,
        ids: &[i64],
        scope: &NoteScope,
        now_ms: i64,
    ) -> Result<Vec<(i64, bool)>, String> {
        self.with_connection(|conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let outcomes = dismiss_notes_on(&tx, ids, scope, now_ms)?;
            tx.commit()?;
            Ok::<_, rusqlite::Error>(outcomes)
        })
        .map_err(|error| error.to_string())
    }

    fn notes_where(
        &self,
        sql: &str,
        binds: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<StoredNote>, String> {
        let connection = self.lock();
        let mut statement = connection
            .prepare_cached(sql)
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(binds, note_row)
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<_, _>>()
            .map_err(|error| error.to_string())
    }

    /// A project's memories that may be shown: active or permanent, and not
    /// expired at `now_ms`.
    pub fn project_memories(
        &self,
        project: &str,
        now_ms: i64,
    ) -> Result<Vec<StoredMemory>, String> {
        let connection = self.lock();
        let mut statement = connection
            .prepare_cached(
                "SELECT id, owner_id, origin_category, content, importance, status, expires_at,
                        superseded_by_memory_id, updated_at, last_seen_at, verified_at
                   FROM memories
                  WHERE level = 'project' AND owner_id = ?1 AND status IN ('active', 'permanent')
                    AND (expires_at IS NULL OR expires_at > ?2)
                  ORDER BY COALESCE(importance, 50) DESC, id ASC",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![project, now_ms], |row| {
                Ok(StoredMemory {
                    id: row.get(0)?,
                    project_path: row.get(1)?,
                    category: row.get(2)?,
                    content: row.get(3)?,
                    importance: row.get(4)?,
                    status: row
                        .get::<_, Option<String>>(5)?
                        .unwrap_or_else(|| "active".into()),
                    expires_at: row.get(6)?,
                    superseded_by_memory_id: row.get(7)?,
                    updated_at: row.get(8)?,
                    last_seen_at: row.get(9)?,
                    verified_at: row.get(10)?,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<_, _>>()
            .map_err(|error| error.to_string())
    }

    /// The active user profile, oldest first, and its highest id: the active
    /// global memories. A memory moved from the old user-memory table keeps
    /// its old id and promotion time in `metadata_json`, so a history head
    /// rendered before the move orders and compares it as it did.
    pub fn user_profile(&self) -> Result<(Vec<String>, i64), String> {
        let connection = self.lock();
        let mut statement = connection
            .prepare_cached(
                "SELECT COALESCE(json_extract(metadata_json, '$.user_memory_id'), id), content
                   FROM memories WHERE level = 'global' AND status = 'active'
                  ORDER BY COALESCE(json_extract(metadata_json, '$.promoted_at'), created_at) ASC,
                           COALESCE(json_extract(metadata_json, '$.user_memory_id'), id) ASC",
            )
            .map_err(|error| error.to_string())?;
        let rows: Vec<(i64, String)> = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|error| error.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|error| error.to_string())?;
        let max_id = rows.iter().map(|(id, _)| *id).max().unwrap_or(0);
        Ok((
            rows.into_iter().map(|(_, content)| content).collect(),
            max_id,
        ))
    }

    /// These memories' rows, whatever their status.
    pub fn memories_by_ids(&self, ids: &[i64]) -> Result<Vec<StoredMemory>, String> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let connection = self.lock();
        let mut statement = connection
            .prepare_cached(
                "SELECT id, owner_id, origin_category, content, importance, status, expires_at,
                        superseded_by_memory_id, updated_at, last_seen_at, verified_at
                   FROM memories WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(|error| error.to_string())?;
        let ids = serde_json::to_string(ids).map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![ids], |row| {
                Ok(StoredMemory {
                    id: row.get(0)?,
                    project_path: row.get(1)?,
                    category: row.get(2)?,
                    content: row.get(3)?,
                    importance: row.get(4)?,
                    status: row
                        .get::<_, Option<String>>(5)?
                        .unwrap_or_else(|| "active".into()),
                    expires_at: row.get(6)?,
                    superseded_by_memory_id: row.get(7)?,
                    updated_at: row.get(8)?,
                    last_seen_at: row.get(9)?,
                    verified_at: row.get(10)?,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<_, _>>()
            .map_err(|error| error.to_string())
    }

    /// Delete a session's summaries from `sequence` on, after a revert removed
    /// messages they cover. Discard any stretches that covered those summaries,
    /// and what the summaries' runs found that no memory was made from yet.
    pub fn delete_compartments_from(
        &self,
        harness: &str,
        session: &str,
        sequence: i64,
    ) -> Result<(), String> {
        let withdrawn = self
            .with_connection(|conn| -> rusqlite::Result<Withdrawn> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let withdrawn = Self::delete_compartments_in(&tx, harness, session, sequence)?;
                tx.commit()?;
                Ok(withdrawn)
            })
            .map_err(|error| error.to_string())?;
        self.tell_withdrawn(&withdrawn);
        Ok(())
    }

    fn tell_withdrawn(&self, withdrawn: &Withdrawn) {
        for project in &withdrawn.projects {
            if !crate::memory_levels::is_reserved_project_key(project) {
                self.changed(Change::project_memories(project));
            }
        }
        if withdrawn.observations > 0 {
            self.changed(Change::global_memories());
        }
    }

    fn delete_compartments_in(
        tx: &Connection,
        harness: &str,
        session: &str,
        sequence: i64,
    ) -> rusqlite::Result<Withdrawn> {
        let projects = first_turn::withdraw(tx, harness, session, sequence)?;
        // An observation names no summary, but it was stored with its summary
        // and names that summary's messages (or its whole run's, which end
        // where the run's last summary does). One the agent left itself has a
        // time of its own, so it stays, and so does one the review has read.
        let observations = tx.execute(
            "DELETE FROM memory_observations
              WHERE session_id = ?1 AND consumed_at IS NULL
                AND EXISTS (SELECT 1 FROM compartments c
                             WHERE c.session_id = ?1 AND c.harness = ?2 AND c.sequence >= ?3
                               AND c.created_at = memory_observations.created_at
                               AND c.end_message = memory_observations.source_end_ordinal)",
            params![session, harness, sequence],
        )?;
        // An event without a compartment id cannot be attributed to
        // one of the summaries being removed.
        tx.execute(
            "DELETE FROM compartment_events WHERE session_id = ?1 AND harness = ?2
              AND compartment_id IN (SELECT id FROM compartments
               WHERE session_id = ?1 AND harness = ?2 AND sequence >= ?3)",
            params![session, harness, sequence],
        )?;
        tx.execute(
            "DELETE FROM compartments WHERE session_id = ?1 AND harness = ?2 AND sequence >= ?3",
            params![session, harness, sequence],
        )?;
        tx.execute(
            "DELETE FROM history_stretches WHERE session_id = ?1 AND harness = ?2 AND last_sequence >= ?3",
            params![session, harness, sequence],
        )?;
        Ok(Withdrawn {
            projects,
            observations,
        })
    }

    #[cfg(not(feature = "context-db-timing"))]
    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(feature = "context-db-timing")]
    #[track_caller]
    fn lock(&self) -> timing::Guard<'_> {
        self.timing.lock(&self.connection)
    }

    /// Drain opt-in lock measurements, including direct storage methods.
    #[cfg(feature = "context-db-timing")]
    pub fn take_lock_samples(&self) -> Vec<timing::Sample> {
        self.timing.take()
    }

    #[cfg(feature = "context-db-timing")]
    pub fn lock_recorder(&self) -> timing::Recorder {
        self.timing.recorder()
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "context_db_test_open_hooks.rs"]
pub mod test_open_hooks;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revert_deletes_only_stretches_at_or_after_the_cut() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        seed_revert(&db);
        db.delete_compartments_from("pi", "s1", 4).unwrap();
        let (summaries, stretches) = revert_rows(&db);
        assert_eq!(summaries, ["s1/pi/3", "s2/pi/4"]);
        assert_eq!(stretches, ["s1/opencode/4", "s1/pi/3", "s2/pi/4"]);
    }

    #[test]
    fn revert_stretch_delete_failure_rolls_back_summary_and_event_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        seed_revert(&db);
        let before = revert_rows(&db);
        db.with_connection(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_stretch_delete BEFORE DELETE ON history_stretches
             WHEN NOT EXISTS (SELECT 1 FROM compartments
                  WHERE session_id = 's1' AND harness = 'pi' AND sequence >= 4)
             BEGIN SELECT RAISE(ABORT, 'injected after summary delete'); END;",
            )
        })
        .unwrap();

        let error = db.delete_compartments_from("pi", "s1", 4).unwrap_err();
        assert!(error.contains("injected after summary delete"), "{error}");
        assert_eq!(revert_rows(&db), before);
        assert_eq!(
            db.with_connection(|conn| {
                conn.query_row(
            "SELECT count(*) FROM compartment_events WHERE session_id = 's1' AND harness = 'pi'",
            [], |row| row.get::<_, i64>(0),
        )
            })
            .unwrap(),
            1
        );
    }

    fn seed_revert(db: &ContextDb) {
        db.with_connection(|conn| conn.execute_batch(
            "INSERT INTO compartments (id, session_id, harness, sequence, start_message, end_message,
                                       title, content, created_at) VALUES
                 (1, 's1', 'pi', 3, 1, 3, 'a', 'old', 0),
                 (2, 's1', 'pi', 4, 4, 4, 'b', 'cut', 0),
                 (3, 's1', 'pi', 5, 5, 5, 'c', 'new', 0),
                 (4, 's2', 'pi', 4, 4, 4, 'd', 'other session', 0);
             INSERT INTO compartment_events (session_id, harness, compartment_id, kind, created_at)
                  VALUES ('s1', 'pi', 2, 'decision', 0);
             INSERT INTO history_stretches (session_id, harness, stretch_index, first_sequence,
                   last_sequence, first_message, last_message, members, input_tokens, input_fingerprint,
                   created_at) VALUES ('s1', 'pi', 1, 1, 3, 1, 3, 3, 100, 'a', 0),
                   ('s1', 'pi', 2, 4, 4, 4, 4, 1, 100, 'b', 0),
                   ('s1', 'pi', 3, 5, 5, 5, 5, 1, 100, 'c', 0),
                   ('s1', 'opencode', 1, 4, 4, 4, 4, 1, 100, 'd', 0),
                   ('s2', 'pi', 1, 4, 4, 4, 4, 1, 100, 'e', 0);",
        )).unwrap();
    }

    fn revert_rows(db: &ContextDb) -> (Vec<String>, Vec<String>) {
        db.with_connection(|conn| {
            let rows = |sql: &str| {
                conn.prepare(sql).unwrap()
                    .query_map([], |row| row.get::<_, String>(0)).unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>().unwrap()
            };
            (
                rows("SELECT session_id || '/' || harness || '/' || sequence FROM compartments ORDER BY 1"),
                rows("SELECT session_id || '/' || harness || '/' || last_sequence FROM history_stretches ORDER BY 1"),
            )
        })
    }

    /// A run's events and its first primer candidate land with its
    /// summaries; an event names the summary it belongs to by stored id.
    #[test]
    fn a_runs_events_and_primer_candidate_land_with_its_summaries() {
        let dir = std::env::temp_dir().join(format!("ck-mc-recall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = ContextDb::create_for_tests(&dir.join("mc.db")).unwrap();
        let summary = |sequence: u64, start: u64, end: u64| ValidatedCompartment {
            sequence,
            start_message: start,
            end_message: end,
            start_message_id: format!("m{start}"),
            end_message_id: format!("m{end}"),
            title: "Work".into(),
            content: "Did work.".into(),
            p1: Some("Did work.".into()),
            p2: None,
            p3: None,
            p4: None,
            importance: Some(50),
            episode_type: None,
        };
        let recall = Recall {
            events: vec![crate::context_db::ParsedEvent {
                kind: "decision".into(),
                at_compartment: Some(2),
                fields: std::collections::BTreeMap::from([("what".into(), "ship".into())]),
            }],
            primer: Some(PrimerSource {
                project: "pj".into(),
                question: "  How do we ship?  ".into(),
                origin: Some(2),
                source_time: 42,
            }),
            observations: vec![ObservationSource {
                category: "COMMUNICATION".into(),
                content: "Prefers short answers.".into(),
                start_ordinal: 5,
                end_ordinal: 9,
                profile: Some(crate::memory_levels::OriginProfile {
                    name: "@cortexkit/memory-swe".into(),
                    version: "1.0.0".into(),
                    digest: "sha256:d".into(),
                }),
                project_id: Some("pj-1".into()),
                workspace_id: None,
            }],
            project: Some("pj-1".into()),
        };
        db.publish_summaries(
            "opencode",
            "s1",
            &[summary(0, 1, 4), summary(1, 5, 9)],
            None,
            &recall,
            7,
        )
        .unwrap();
        db.with_connection(|conn| {
            let second: i64 = conn
                .query_row("SELECT id FROM compartments WHERE sequence = 1", [], |row| row.get(0))
                .unwrap();
            let (event_compartment, kind): (i64, String) = conn
                .query_row("SELECT compartment_id, kind FROM compartment_events", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap();
            assert_eq!((event_compartment, kind.as_str()), (second, "decision"));
            let primer: (String, String, String, i64) = conn
                .query_row(
                    "SELECT normalized_question, source_start_message_id, source_end_message_id, source_message_time FROM primer_candidates",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!(primer, ("how do we ship".into(), "m5".into(), "m9".into(), 42));
            let observation: (String, String, String, String, i64, i64, Option<i64>) = conn
                .query_row(
                    "SELECT proposed_category, content, origin_profile, project_id,
                            source_start_ordinal, source_end_ordinal, consumed_at
                       FROM memory_observations WHERE session_id = 's1'",
                    [],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(
                observation,
                (
                    "COMMUNICATION".into(),
                    "Prefers short answers.".into(),
                    "@cortexkit/memory-swe".into(),
                    "pj-1".into(),
                    5,
                    9,
                    None
                )
            );
            // The session is recorded as its project's, with the publish's time.
            let mapping: (String, String, i64) = conn
                .query_row(
                    "SELECT harness, project_path, updated_at FROM session_projects WHERE session_id = 's1'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(mapping, ("opencode".into(), "pj-1".into(), 7));
        });
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A publish names the session's project in `session_projects`, the newest
    /// one winning; a session whose route named no project gets no row, so
    /// its events stay out of every project's reads.
    #[test]
    fn a_publish_records_the_sessions_project_only_when_it_has_one() {
        let dir =
            std::env::temp_dir().join(format!("ck-mc-session-project-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = ContextDb::create_for_tests(&dir.join("mc.db")).unwrap();
        let summary = |sequence: u64| ValidatedCompartment {
            sequence,
            start_message: sequence * 10,
            end_message: sequence * 10 + 5,
            start_message_id: format!("m{sequence}a"),
            end_message_id: format!("m{sequence}b"),
            title: "Work".into(),
            content: "Did work.".into(),
            p1: Some("Did work.".into()),
            p2: None,
            p3: None,
            p4: None,
            importance: Some(50),
            episode_type: None,
        };
        let recall = |project: Option<&str>| Recall {
            project: project.map(str::to_owned),
            ..Recall::default()
        };
        db.publish_summaries("opencode", "loose", &[summary(0)], None, &recall(None), 3)
            .unwrap();
        db.publish_summaries(
            "opencode",
            "s1",
            &[summary(0)],
            None,
            &recall(Some("pj-a")),
            4,
        )
        .unwrap();
        db.publish_summaries(
            "opencode",
            "s1",
            &[summary(1)],
            None,
            &recall(Some("pj-b")),
            5,
        )
        .unwrap();
        db.with_connection(|conn| {
            let rows: Vec<(String, String, i64)> = conn
                .prepare("SELECT session_id, project_path, updated_at FROM session_projects ORDER BY session_id")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(rows, vec![("s1".into(), "pj-b".into(), 5)]);
        });
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reverting_a_summary_removes_only_its_linked_events_before_republication() {
        use crate::context_db::ParsedEvent;

        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
        let publish = |harness: &str, sequence: u64, kind: &str, now: i64, unlinked: bool| {
            let summary = ValidatedCompartment {
                sequence,
                start_message: 1 + sequence * 10,
                end_message: 10 + sequence * 10,
                start_message_id: format!("m{sequence}a"),
                end_message_id: format!("m{sequence}b"),
                title: "Work".into(),
                content: "Did work.".into(),
                p1: Some("Did work.".into()),
                p2: None,
                p3: None,
                p4: None,
                importance: Some(50),
                episode_type: None,
            };
            let event = |kind: &str, at_compartment| ParsedEvent {
                kind: kind.into(),
                at_compartment,
                fields: Default::default(),
            };
            let mut events = vec![event(kind, Some(1))];
            if unlinked {
                events.push(event("unlinked", None));
            }
            db.publish_summaries(
                harness,
                "shared-session-id",
                &[summary],
                None,
                &Recall {
                    events,
                    ..Recall::default()
                },
                now,
            )
            .unwrap();
        };
        publish("opencode", 1, "earlier", 1, false);
        publish("opencode", 2, "replaced", 2, true);
        publish("pi", 3, "other-harness", 3, false);
        db.delete_compartments_from("opencode", "shared-session-id", 2)
            .unwrap();
        publish("opencode", 2, "replaced", 4, false);
        let events: Vec<(String, i64)> = db.with_connection(|conn| {
            conn.prepare("SELECT kind, created_at FROM compartment_events ORDER BY id")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        });
        assert_eq!(
            events,
            [
                ("earlier".into(), 1),
                ("unlinked".into(), 2),
                ("other-harness".into(), 3),
                ("replaced".into(), 4)
            ]
        );
    }

    /// A revert takes the observations its summaries' runs left for the
    /// review, and no other: not one the review has read, one the agent left
    /// itself, one of an earlier summary or one of another session.
    #[test]
    fn a_revert_withdraws_the_waiting_observations_of_its_summaries() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO compartments (id, session_id, harness, sequence, start_message, end_message,
                                           title, content, created_at) VALUES
                     (1, 's1', 'pi', 1, 1, 10, 'a', 'kept', 100),
                     (2, 's1', 'pi', 2, 11, 20, 'b', 'cut', 200),
                     (3, 's1', 'pi', 3, 21, 30, 'c', 'cut', 200);
                 INSERT INTO memory_observations (content, session_id, source_start_ordinal,
                         source_end_ordinal, created_at, consumed_at) VALUES
                     ('earlier', 's1', 1, 10, 100, NULL),
                     ('reverted', 's1', 11, 20, 200, NULL),
                     ('reverted whole run', 's1', 11, 30, 200, NULL),
                     ('read', 's1', 11, 20, 200, 300),
                     ('from the agent', 's1', 20, 20, 150, NULL),
                     ('from a nightly run', 's1', NULL, NULL, 200, NULL),
                     ('other session', 's2', 11, 20, 200, NULL);",
            )
        })
        .unwrap();
        db.delete_compartments_from("pi", "s1", 2).unwrap();
        let left: Vec<String> = db
            .with_connection(|conn| {
                conn.prepare("SELECT content FROM memory_observations ORDER BY id")
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
            })
            .unwrap();
        assert_eq!(
            left,
            [
                "earlier",
                "read",
                "from the agent",
                "from a nightly run",
                "other session"
            ]
        );
    }

    #[test]
    fn a_fresh_store_opens_and_round_trips_summaries() {
        let dir = std::env::temp_dir().join(format!("ck-mc-context-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = ContextDb::create_for_tests(&dir.join("mc.db")).unwrap();
        for connection in [None, Some(ContextDb::fresh_in_memory())] {
            let try_unclassified_key = |conn: &mut Connection| {
                let error = conn.execute(
                    "INSERT INTO schema_migrations_meta(key, value) VALUES ('unknown-test-key', '{}')",
                    [],
                ).unwrap_err();
                assert!(error.to_string().contains("unclassified"), "{error}");
            };
            match connection {
                None => db.with_connection(try_unclassified_key),
                Some(mut conn) => try_unclassified_key(&mut conn),
            }
        }
        let compartment = ValidatedCompartment {
            sequence: 1,
            start_message: 1,
            end_message: 4,
            start_message_id: "m0".into(),
            end_message_id: "m3".into(),
            title: "Setup".into(),
            content: "Set things up.".into(),
            p1: Some("Set things up.".into()),
            p2: Some("Setup.".into()),
            p3: Some("Setup.".into()),
            p4: Some("Setup".into()),
            importance: Some(70),
            episode_type: Some("build".into()),
        };
        db.append_compartments("opencode", "s1", std::slice::from_ref(&compartment), 7)
            .unwrap();
        let stored = db.compartments("opencode", "s1").unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].title, "Setup");
        assert_eq!(stored[0].importance, 70);
        assert_eq!(stored[0].legacy, 0);
        assert!(db.compartments("pi", "s1").unwrap().is_empty());
        assert!(db
            .append_compartments("opencode", "s1", &[compartment], 8)
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A row whose `content` equals its most detailed tier holds that text
    /// once, read from the store or made from a run's reply alike, and a row
    /// whose two differ keeps both texts as they are.
    #[test]
    fn content_equal_to_p1_is_held_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
        let compartment = |sequence: u64, content: &str, p1: &str| ValidatedCompartment {
            sequence,
            start_message: sequence,
            end_message: sequence,
            start_message_id: format!("m{sequence}"),
            end_message_id: format!("m{sequence}"),
            title: "Work".into(),
            content: content.into(),
            p1: Some(p1.into()),
            p2: None,
            p3: None,
            p4: None,
            importance: Some(60),
            episode_type: None,
        };
        let same = compartment(1, "Kept the prefix stable.", "Kept the prefix stable.");
        let differs = compartment(2, "The flat body.", "The detailed tier.");
        db.append_compartments("opencode", "s1", &[same.clone(), differs.clone()], 7)
            .unwrap();
        let stored = db.compartments("opencode", "s1").unwrap();
        let made = [
            StoredCompartment::from(&same),
            StoredCompartment::from(&differs),
        ];
        for rows in [&stored[..], &made[..]] {
            let p1 = rows[0].p1.as_ref().unwrap();
            assert!(Arc::ptr_eq(&rows[0].content, p1), "equal texts are one");
            assert_eq!(&*rows[0].content, "Kept the prefix stable.");
            assert_eq!(&**rows[1].p1.as_ref().unwrap(), "The detailed tier.");
            assert_eq!(&*rows[1].content, "The flat body.");
        }
    }
}

/// What a summary run records for recall besides its summaries, as the
/// plugin's publisher does (`compartment-runner-incremental.ts`): its events
/// (`compartment_events`), with a project its first primer candidate
/// (`primer_candidates`, read by the dashboard and `ctx_search`, never shown
/// in the prompt), and what it noticed about the person
/// (`memory_observations`, read only by the global review). With a project,
/// the session is also recorded as that project's (`session_projects`), so a
/// read of a project's stored events (the dreamer's reflect task) finds them.
#[derive(Clone, Debug, Default)]
pub struct Recall {
    pub events: Vec<ParsedEvent>,
    pub primer: Option<PrimerSource>,
    pub observations: Vec<ObservationSource>,
    /// The session's project id; `None` when its route named no project,
    /// and then no project mapping is written.
    pub project: Option<String>,
}

/// One observation about the person and where it came from.
#[derive(Clone, Debug)]
pub struct ObservationSource {
    /// The user category tag the summarizer filed it under.
    pub category: String,
    pub content: String,
    /// The message ordinals of the summary it came from; the whole run when
    /// the summarizer named none.
    pub start_ordinal: u64,
    pub end_ordinal: u64,
    /// The profile whose prompt asked for it.
    pub profile: Option<crate::memory_levels::OriginProfile>,
    pub project_id: Option<String>,
    pub workspace_id: Option<String>,
}

/// A primer candidate and where it came from.
#[derive(Clone, Debug)]
pub struct PrimerSource {
    pub project: String,
    pub question: String,
    /// 1-based index into the run's summaries; outside them, the whole run.
    pub origin: Option<u64>,
    /// When the first message of its source was written.
    pub source_time: i64,
}

/// A primer question normalized as the plugin's `normalizePrimerQuestion`.
/// Primer promotion normalizes a primer's own question the same way to
/// match it against these.
pub fn normalize_primer_question(question: &str) -> String {
    let lowered = question
        .trim()
        .to_lowercase()
        .replace(['\u{201c}', '\u{201d}'], "\"")
        .replace('\u{2019}', "'");
    let collapsed = lowered.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_end_matches(['?', '.', '!'])
        .trim()
        .to_owned()
}

/// What a revert took back with a session's summaries before it became a
/// memory.
#[derive(Default)]
struct Withdrawn {
    /// The projects that lost candidate facts.
    projects: Vec<String>,
    /// How many observations about the person went.
    observations: usize,
}

/// Why a run's summaries were not stored.
#[derive(Debug)]
pub struct PublishFailed {
    pub error: String,
    pub fault: PublishFault,
}

/// What a failed store of a run's summaries says about the next try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishFault {
    /// The person deleted something covered by the input after it was selected.
    InputDeleted,
    /// The next try may succeed: the disk was full, or the store busy.
    Passing,
    /// Rows with their numbers are there already. After a commit that took
    /// effect but reported an error they are these summaries themselves. They
    /// can also be another chat's: the numbers are unique for a chat id
    /// across harnesses, while a chat reads only its own harness's rows.
    Taken,
    /// Their publication is over, so they can never be stored.
    Over,
}

impl From<rusqlite::Error> for PublishFailed {
    fn from(error: rusqlite::Error) -> Self {
        let fault = match &error {
            rusqlite::Error::ToSqlConversionFailure(why)
                if why.is::<first_turn::Unpublishable>() =>
            {
                PublishFault::Over
            }
            rusqlite::Error::SqliteFailure(code, _)
                if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
            {
                PublishFault::Taken
            }
            _ => PublishFault::Passing,
        };
        Self {
            error: error.to_string(),
            fault,
        }
    }
}

pub struct PublishedSummaries {
    pub ids: Vec<i64>,
    pub events: usize,
    candidates: usize,
}

fn store_recall(
    tx: &rusqlite::Transaction,
    harness: &str,
    session: &str,
    compartments: &[ValidatedCompartment],
    ids: &[i64],
    recall: &Recall,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    if let Some(project) = recall.project.as_deref().filter(|project| {
        !project.is_empty() && !crate::memory_levels::is_reserved_project_key(project)
    }) {
        // A session belongs to one project: the newest publish names it.
        tx.execute(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(session_id, harness) DO UPDATE SET
                 project_path = excluded.project_path, updated_at = excluded.updated_at",
            params![session, harness, project, now_ms],
        )?;
    }
    let mut events = 0;
    for event in &recall.events {
        // `at_compartment` is 1-based into the run's summaries.
        let id = event
            .at_compartment
            .and_then(|at| at.checked_sub(1))
            .and_then(|index| ids.get(index as usize).copied());
        events += tx.execute(
            "INSERT INTO compartment_events (session_id, compartment_id, kind, at_compartment, fields_json, created_at, harness) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session,
                id,
                event.kind,
                event.at_compartment.map(|at| at as i64),
                serde_json::to_string(&event.fields).unwrap_or_else(|_| "{}".into()),
                now_ms,
                harness,
            ],
        )?;
    }
    for observation in &recall.observations {
        if let Some(project) = &observation.project_id {
            crate::memory_levels::require_fact_scope(project)?;
        }
        let profile = observation.profile.as_ref();
        tx.execute(
            "INSERT INTO memory_observations (content, proposed_category, origin_profile,
                 origin_profile_version, origin_profile_digest, session_id, project_id,
                 workspace_id, source_start_ordinal, source_end_ordinal, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                observation.content,
                observation.category,
                profile.map(|profile| &profile.name),
                profile.map(|profile| &profile.version),
                profile.map(|profile| &profile.digest),
                session,
                observation.project_id,
                observation.workspace_id,
                observation.start_ordinal as i64,
                observation.end_ordinal as i64,
                now_ms,
            ],
        )?;
    }
    let (Some(primer), Some(first), Some(last)) =
        (&recall.primer, compartments.first(), compartments.last())
    else {
        return Ok(events);
    };
    crate::memory_levels::require_fact_scope(&primer.project)?;
    let question = primer.question.trim();
    if question.is_empty() {
        return Ok(events);
    }
    let origin = primer
        .origin
        .and_then(|at| at.checked_sub(1))
        .and_then(|index| compartments.get(index as usize));
    let (start, end) = origin.map_or((first, last), |origin| (origin, origin));
    tx.execute(
        "INSERT INTO primer_candidates (project_path, harness, session_id, question, normalized_question, source_compartment_start, source_compartment_end, source_start_message_id, source_end_message_id, source_message_time, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(project_path, harness, session_id, source_start_message_id, source_end_message_id)
         DO UPDATE SET question = excluded.question, normalized_question = excluded.normalized_question,
            source_compartment_start = excluded.source_compartment_start,
            source_compartment_end = excluded.source_compartment_end,
            source_message_time = excluded.source_message_time,
            created_at = MIN(primer_candidates.created_at, excluded.created_at)",
        params![
            primer.project,
            harness,
            session,
            question,
            normalize_primer_question(question),
            start.start_message as i64,
            end.end_message as i64,
            start.start_message_id,
            end.end_message_id,
            primer.source_time,
            now_ms,
        ],
    )?;
    Ok(events)
}
