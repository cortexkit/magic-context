//! ck-mc's own store: per session, the decisions that are not in the
//! runner's transcript or view and must survive a restart. Views themselves
//! are not kept here: after a restart ck-mc takes the runner's current view
//! with `session.applied_view`, so this store is small and close to a cache.
//!
//! Version 4 keeps large immutable history text apart from the mutable state
//! rows. Rolling back to a version-3 build requires restoring its store backup.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(test)]
type SaveObserver = Box<dyn FnOnce(&mut rusqlite::Connection)>;

#[cfg(test)]
thread_local! {
    /// Inspect the connection whose transaction will save the state, after its busy policy is set.
    pub(crate) static BEFORE_SAVE: std::cell::RefCell<Option<SaveObserver>> = const { std::cell::RefCell::new(None) };
}
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::memory_profile::MemoryContext;
use crate::summary::head::Baseline;

pub(crate) mod chat_rows;
pub(crate) mod saved_state;

pub use crate::storage_values::StoreFault;
pub(crate) use crate::storage_values::{
    bind_unsigned, read_optional_unsigned, read_unsigned, store_failed,
};
pub use saved_state::LoadError;

/// A person's run answer, saved with the view decision it reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandAnswer {
    pub(crate) request_id: String,
    pub(crate) request_digest: String,
    pub(crate) answer: cortexkit_role_user_commands::RunReply,
    pub(crate) stored_at: i64,
    pub(crate) principal: String,
    pub(crate) caller: cortexkit_role_user_commands::Caller,
}

fn no_command_answers(answers: &Arc<Vec<CommandAnswer>>) -> bool {
    answers.is_empty()
}

#[cfg(test)]
#[path = "store_live_reader_803f807b83.rs"]
pub(crate) mod live_reader;

/// The scope of the last runner Setup, not the scope of a tool call or move.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupScope {
    pub workdir: Option<String>,
    pub project: Option<crate::route::Project>,
    pub agent_id: Option<String>,
}

pub(crate) enum PersonalNightlyChat {
    Identified {
        project: Option<String>,
        folder: Option<String>,
        at: i64,
    },
    Damaged,
}

/// What a session keeps across a restart.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Durable {
    /// The offline mover can repeat its reply until a serving session saves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_reply: Option<MoveReplyReceipt>,
    #[serde(default, skip_serializing_if = "no_command_answers")]
    pub command_answers: Arc<Vec<CommandAnswer>>,
    /// Anchored manual summary boundary, retained until summaries cover it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapup_target: Option<crate::session::wrapup::Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapup_history: Option<crate::session::wrapup::History>,
    /// The cut the host requires even when a longer, independently owned
    /// wrap-up supplies the summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_compaction: Option<crate::session::host_compaction::Boundary>,
    #[serde(default, rename = "fork_view", skip_serializing_if = "Option::is_none")]
    pub prepared_view: Option<crate::session::PreparedView>,
    #[serde(
        default,
        skip_serializing_if = "crate::management::Management::managed"
    )]
    pub management: crate::management::Management,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapup_retry: Option<crate::session::wrapup_retry::Retry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarizer_status: Option<crate::app_read::summarizer::Saved>,
    #[serde(default)]
    pub app: crate::app_read::SessionState,
    /// Compaction features and conditions, for a tool arriving before Setup
    /// after a restart. Older rows recover these at their next Setup.
    #[serde(default)]
    pub compaction: Option<(
        crate::preset::Features,
        cortexkit_role_compaction::notice::Conditions,
    )>,
    /// The preset used to select tools for a compacting session restored before Setup.
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_scope: Option<SetupScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_scope: Option<crate::route::ChatScope>,
    /// Some Setup calls carry no stamp. Remember that separately from a row
    /// written before Setup began saving that fact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_unscoped: Option<bool>,
    #[serde(default)]
    pub pending_keep: Option<BTreeSet<(String, String)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_checkpoint: Option<crate::session::KeepCheckpoint>,
    #[serde(default)]
    pub head_stale: bool,
    /// The runner applied a view of ck-mc's that cuts, a move installed the
    /// session's first view, or the chat arrived with summaries and no saved
    /// state, so its host may hold a compaction marker.
    /// Left out of the saved text while false, so other sessions' rows don't
    /// change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub marker_possible: bool,
    /// Reserved reminder ids, independent of the runner's notice numbering.
    #[serde(default)]
    pub reminder_counter: u64,
    #[serde(
        default,
        skip_serializing_if = "crate::session::ReminderRecords::is_empty"
    )]
    pub reminder_records: crate::session::ReminderRecords,
    /// Host rendering fallbacks live in the existing session JSON, so older
    /// stores load with no exclusions and need no schema migration.
    #[serde(
        default,
        skip_serializing_if = "crate::session::render_failed::State::is_empty"
    )]
    pub render_failed: crate::session::render_failed::State,
    /// The highest view version ck-mc has built, so none is used twice.
    pub version: u64,
    /// The view version the runner last reported applying, which a
    /// reading's `last_prompt_view` is judged against.
    #[serde(default)]
    pub newest_applied: u64,
    /// The newest reading measured a request rendered with an older view,
    /// so pressure counts as unknown until a reading under the current view.
    #[serde(default)]
    pub reading_stale: bool,
    /// The stale reading last ignored: prompt size, the view it named, and
    /// the applied view it was judged against.
    #[serde(default)]
    pub ignored_reading: Option<(u64, u64, u64)>,
    /// The runner named views it had already replaced; its view versions
    /// are ignored until a reading names the applied view, or a Setup.
    #[serde(default)]
    pub prompt_views_untrusted: bool,
    /// The different readings ignored under that applied view, with the view
    /// each named. Left out while there are none, so rows saved before it
    /// existed don't change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub late_readings: Vec<(u64, u64)>,
    /// The prompt size the newest view was built on, so a restart doesn't
    /// take a repeat of it, from before any request under that view was
    /// measured, for new pressure. Left out of the saved text while there is
    /// none, so other sessions' rows don't change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_reading: Option<crate::session::SpentReading>,
    /// Keep notice counts across restarts; rides never supply them.
    #[serde(default, skip_serializing_if = "crate::prompt_notes::Notes::is_empty")]
    pub notes: crate::prompt_notes::Notes,
    /// Parts the model asked to drop that no view carries yet.
    pub queued: BTreeSet<(String, String)>,
    pub reclaim_bookmark: u64,
    /// Saved with the same value as `reclaim_bookmark` for older builds
    /// that still read a separate notice mark.
    #[serde(default)]
    pub notice_reclaim_bookmark: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub swept_this_stay: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_due: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub kept_parts: BTreeSet<(String, String)>,
    pub emergency_latched: bool,
    pub keep_requested: bool,
    /// What the head's `m[0]` holds, so a restart does not re-render it.
    pub baseline: Option<Arc<Baseline>>,
    /// The `ctx_reduce` reminders' cadence, so a restart neither repeats a
    /// reminder nor forgets a grace.
    #[serde(default)]
    pub nudges: crate::nudges::State,
    /// When the session last got a clock note, so a restart sends no extra
    /// one, and whether its plan refused one. Left out of the saved text
    /// until a note is sent or refused, so other sessions' rows don't change.
    #[serde(default, skip_serializing_if = "crate::clock_note::State::is_empty")]
    pub clock_note: crate::clock_note::State,
    /// The ordinal of the last message the applied view cuts, where reading
    /// the transcript starts again after a restart.
    #[serde(default)]
    pub cut: Option<u64>,
    /// Messages a person wrote before the cut, for the reminders' cadence.
    #[serde(default)]
    pub pruned_turns: u64,
    /// How far each compressed text part is compressed.
    #[serde(default)]
    pub caveman: crate::lanes::CavemanState,
    /// The summarizer's drain quota.
    #[serde(default)]
    pub drain: crate::summary::drain::Drain,
    /// The newest message a summary run made no progress on, so a restart
    /// does not pay for the same run again.
    #[serde(default)]
    pub no_progress: Option<(String, bool)>,
    /// The prompt a run already summarized past, so a restart does not lift
    /// it twice.
    #[serde(default)]
    pub floor_lifted_for: Option<String>,
    /// A live-prompt floor marked for the next pass, including its transcript
    /// ordinal so a replaced prompt cannot spend an earlier mark.
    #[serde(default)]
    pub floor_pending_for: Option<(u64, String)>,
    /// Views handed to the runner that it has not yet confirmed applying,
    /// with the state each replaced, so a refusal after a restart can
    /// still put it back.
    #[serde(default)]
    pub unconfirmed: Vec<crate::session::Unconfirmed>,
    /// A summary was published that no view the runner took shows yet.
    #[serde(default)]
    pub summary_unshown: bool,
    /// For a moved session, the last entry the destination cannot load: no
    /// later view may cut before it. Left out of the saved text
    /// for every other session, so their rows don't change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_floor: Option<crate::session::MoveFloor>,
    /// The entry id of the runner's signed floor: after a tool-set change on
    /// a model whose signed reasoning is bound to the request prefix, the
    /// runner strips signed reasoning at or before this entry. It is the
    /// floor the runner last stated (or none, after a refusal showed the
    /// runner does not apply it), so a restart starts from it. Left out of
    /// the saved text while there is none, so other sessions' rows don't
    /// change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_floor: Option<String>,
    /// Tag numbers the runner refused as `numbers_unknown`: history it
    /// serves without part numbers. The refusal holds for the session's
    /// life, so they are never asked for again, after a restart too. Left
    /// out of the saved text while empty, so other sessions' rows don't
    /// change.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub numbers_unknown_tags: std::collections::BTreeSet<u64>,
    /// The cut message and the message after it, as a ready index held them
    /// while the summaries agreed with the transcript: when the runner
    /// refuses to read the cut message, the message after it read inside the
    /// runner's window stands in for the summary check. Left out of the
    /// saved text while there is none; an older build ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_witness: Option<crate::session::stand_in::SummaryWitness>,
    /// The summaries a revert took from the chat whose rows `mc.db` could not
    /// delete then. Left out of the saved text while there are none, so other
    /// sessions' rows don't change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_summaries: Option<crate::session::RevertedSummaries>,
}

impl Durable {
    /// Accepting an offer updates the saved cut and drains its queued drops
    /// before the runner applies the view. A move starts from the applied
    /// cut, with drops carried only by later offers still waiting to land.
    pub(crate) fn move_frozen_state(&self) -> (Option<u64>, crate::move_in::closed::QueuedDrops) {
        let mut pending = self
            .unconfirmed
            .iter()
            .filter(|offer| offer.view.version > self.newest_applied)
            .peekable();
        let cut = pending
            .peek()
            .map_or(self.cut, |offer| offer.move_prior_cut());
        let mut queued = self.queued.clone();
        queued.extend(pending.flat_map(|offer| offer.move_unapplied_drops().cloned()));
        (cut, queued)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MoveReplyReceipt {
    pub checksum: String,
    pub reply: String,
}

/// Whether a session worker may save state for a chat now
/// ([`Store::set_save_fence`]).
pub(crate) type SaveFence = Box<dyn Fn(&SessionRef) -> bool + Send + Sync>;

/// The start of the error a fenced save returns.
pub(crate) const SAVE_FENCED: &str = "save_fenced";

pub struct Store {
    pub(crate) found_schema_version: u32,
    /// Saving before a view is handed to the runner and after the notice job
    /// often writes identical state. Keep one successful value, not an unbounded
    /// per-session cache, so the second call need not encode or write it again.
    last_saved: Mutex<Option<LastSaved>>,
    app_read: Option<crate::app_read::AppRead>,
    text_cache: Mutex<crate::store_text::Cache>,
    #[cfg(test)]
    legacy_v3: bool,
    #[cfg(test)]
    write_max_ns: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    snapshot_writes: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    index_writes: std::sync::atomic::AtomicU64,
    /// View decision rows written: new rows, and rows whose status changed.
    #[cfg(test)]
    decision_inserts: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    decision_updates: std::sync::atomic::AtomicU64,
    /// When expired view decisions were last deleted.
    decisions_pruned: Mutex<std::time::Instant>,
    /// Set on the store that serves chats: refuses a session worker's save for
    /// a chat a move on this computer holds ([`Store::set_save_fence`]).
    save_fence: std::sync::OnceLock<SaveFence>,
    connection: Mutex<Connection>,
    // Keep the offline-command interlock until after SQLite closes. The lock
    // lives on a sidecar so it never interferes with SQLite's database locks.
    _lease: std::fs::File,
    pub(crate) path: PathBuf,
}

/// Lock what the store remembers of its last saves. A panic while one chat's
/// state was encoded or written leaves the lock poisoned. What was remembered
/// then only saves work, so it starts empty again, and the next chat's save
/// goes on instead of failing with the chat that panicked.
fn lock_memory<T: Default>(memory: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    memory.lock().unwrap_or_else(|poisoned| {
        memory.clear_poison();
        let mut held = poisoned.into_inner();
        *held = T::default();
        held
    })
}

/// The state the store saved last, and whose it is.
struct LastSaved {
    key: SessionRef,
    state: Durable,
    /// The digest of the text the row holds. A state also has fields that
    /// are not saved, such as whether the runner accepted a view: when only
    /// those changed, the states differ but the row would not.
    text: [u8; 32],
}

/// What [`Store::save_state`] did.
struct SavedState {
    /// False when the stored row no longer carries the move's receipt: then
    /// nothing was written.
    owns_row: bool,
    /// Whether the view decisions handed along are written too.
    decisions: Result<(), String>,
}

/// Discover every per-session state table so auxiliary state and future
/// schema additions receive the same collision checks as the main state row.
pub(crate) fn session_tables(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut tables = connection.prepare(
        "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' ORDER BY name",
    )?;
    let names = tables
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut result = Vec::new();
    for name in names {
        let mut columns = connection.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let columns = columns
            .query_map([&name], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<BTreeSet<_>>>()?;
        if ["runner", "harness", "session"]
            .iter()
            .all(|column| columns.contains(*column))
        {
            result.push(name);
        }
    }
    Ok(result)
}

/// Delete every row of `key` in each per-session table, with the long texts
/// no other session refers to, in one transaction; how many rows went.
fn clear_rows(connection: &mut Connection, key: &SessionRef) -> Result<u64, String> {
    let mut removed = 0u64;
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("session {}: clearing its state failed: {e}", key.session))?;
    let retired: Vec<String> = transaction
        .prepare("SELECT id FROM state_text_refs WHERE runner=?1 AND harness=?2 AND session=?3")
        .and_then(|mut statement| {
            statement
                .query_map(params![key.runner, key.harness, key.session], |row| {
                    row.get(0)
                })?
                .collect()
        })
        .map_err(|e| e.to_string())?;
    for table in session_tables(&transaction).map_err(|e| e.to_string())? {
        let quoted = table.replace('"', "\"\"");
        removed += transaction
            .execute(
                &format!("DELETE FROM \"{quoted}\" WHERE runner=?1 AND harness=?2 AND session=?3"),
                params![key.runner, key.harness, key.session],
            )
            .map_err(|e| e.to_string())? as u64;
    }
    for id in &retired {
        removed += transaction
            .execute(
                "DELETE FROM state_texts WHERE id=?1 AND NOT EXISTS (SELECT 1 FROM state_text_refs WHERE id=?1)",
                [id],
            )
            .map_err(|e| e.to_string())? as u64;
    }
    transaction
        .commit()
        .map_err(|e| format!("session {}: clearing its state failed: {e}", key.session))?;
    Ok(removed)
}

/// The newest sessions.db schema this build can read and write. Version 6 adds
/// `owner_command_answers`, the stored answers of commands a person runs on
/// memories, notes and the dreamer rather than on one session. Version 7
/// keeps each view decision in its own `view_decisions` row, replacing the
/// one list per session in `app_read_decisions`. Version 8 saves app message
/// rows in a compact binary form and drops `app_read_summaries`: the app
/// reads take a session's summaries from `mc.db`. Version 9 introduces the
/// compatibility mark; it changes no session rows.
pub const SCHEMA_VERSION: u32 = MIGRATIONS[MIGRATIONS.len() - 1].step.version;

use mc_db::schema_compat::{self, Compatibility, Step};
use mc_db::startup_error::{StartupError, StoreFile};

struct Migration {
    step: Step,
    sql: &'static str,
}

// Schemas through 8 are always needed and are built by the legacy initializer.
const MIGRATIONS: &[Migration] = &[Migration {
    step: Step::needed(9),
    sql: "SELECT 1;",
}];

pub fn store_needed_version() -> u32 {
    MIGRATIONS
        .iter()
        .rev()
        .find(|migration| migration.step.harmless.is_none())
        .map_or(8, |migration| migration.step.version)
}

pub(crate) fn serving_compatibility(
    conn: &Connection,
    found: u32,
) -> rusqlite::Result<Compatibility> {
    schema_compat::compare_for_start(
        conn,
        schema_compat::SESSIONS,
        i64::from(found),
        SCHEMA_VERSION,
    )
}

/// How long the record of a view ck-mc built is kept: the apps explain a
/// prompt rewrite from it for this long after the view was offered.
pub(crate) const VIEW_DECISION_RETENTION_DAYS: u64 = 30;
pub(crate) const VIEW_DECISION_RETENTION_MS: u64 =
    VIEW_DECISION_RETENTION_DAYS * 24 * 60 * 60 * 1000;

/// How many of a session's newest view decisions are held in memory, for
/// status updates and the app projection. Older ones stay in the table.
pub(crate) const VIEW_DECISIONS_IN_MEMORY: usize = 256;

/// Expired view decisions are deleted when the store opens, and after that
/// at most this often, with a decision write that happens anyway.
const VIEW_DECISION_PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);

/// One row per view ck-mc built: the decision record as JSON, keyed by the
/// session and the view version the runner reports with each step. `at_ms`
/// is the record's own `at_ms`, kept as a column so expired rows can be
/// found without reading the records.
const VIEW_DECISIONS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS view_decisions (
    runner TEXT NOT NULL,
    harness TEXT NOT NULL,
    session TEXT NOT NULL,
    view_version INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    record TEXT NOT NULL,
    PRIMARY KEY (runner, harness, session, view_version)
);
CREATE INDEX IF NOT EXISTS view_decisions_at ON view_decisions(at_ms);";

/// Versions 5 and 6 kept a session's view decisions as one JSON list. Opening
/// an older store creates it, so the version-4 step can fill it, and the
/// version-7 step then moves its records into `view_decisions` and drops it.
const LEGACY_DECISIONS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS app_read_decisions (
    runner TEXT NOT NULL,
    harness TEXT NOT NULL,
    session TEXT NOT NULL,
    decisions TEXT NOT NULL,
    PRIMARY KEY(runner,harness,session)
);";

/// What changed in a view decision record since it was last written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecisionWrite {
    /// ck-mc offered the view: the record is new and gets its own row.
    Offered,
    /// The view's status changed after its row was written: that one row is
    /// updated.
    StatusChanged,
}

/// How long a person's command answer is kept, so a retried run with the same
/// request id replays it instead of acting twice: at least the 24 hours the
/// user-commands contract asks for.
pub(crate) const OWNER_ANSWER_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// One stored answer of a command whose subject is not a session. Answers
/// are keyed by the subject (its canonical JSON text) and the request id,
/// because the contract scopes a request id to its subject.
const OWNER_ANSWERS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS owner_command_answers (
    subject TEXT NOT NULL,
    request_id TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    answer TEXT NOT NULL,
    stored_at INTEGER NOT NULL,
    principal TEXT NOT NULL,
    caller TEXT NOT NULL,
    PRIMARY KEY (subject, request_id)
);
CREATE INDEX IF NOT EXISTS owner_command_answers_stored ON owner_command_answers(stored_at);";

/// What [`Store::owner_command`] found or did for one request.
#[derive(Debug)]
pub(crate) enum OwnerAnswer<E> {
    /// The request id was answered before; this is that answer, or
    /// `request_conflict` when the earlier request had another body.
    Replayed(cortexkit_role_user_commands::RunReply),
    /// The command ran now and its answer is stored.
    Ran(cortexkit_role_user_commands::RunReply),
    /// The command ran, but its answer could not be stored. A retry finds the
    /// rows it changed moved on and answers `preview_stale`; it never acts
    /// twice.
    RanUnrecorded(cortexkit_role_user_commands::RunReply),
    /// Nothing ran: the command refused, or the store was busy.
    NotRun(Option<E>),
}

/// The identity and audit facts of one owner-subject run.
pub(crate) struct OwnerRequest<'a> {
    pub subject: &'a str,
    pub request_id: &'a str,
    pub digest: &'a str,
    pub principal: &'a str,
    pub caller: &'a cortexkit_role_user_commands::Caller,
}

pub(crate) fn lock_store(path: &Path, exclusive: bool) -> Result<std::fs::File, String> {
    let name = store_lock_path(path)?;
    open_store_lock(path, &name, exclusive, true)?
        .ok_or_else(|| format!("store_lock: {}: lock file is missing", path.display()))
}

fn store_lock_path(path: &Path) -> Result<PathBuf, String> {
    let canonical = if path.exists() {
        path.canonicalize()
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()
            .map(|parent| parent.join(path.file_name().unwrap_or_default()))
    }
    .map_err(|error| format!("store_lock: {}: {error}", path.display()))?;
    let mut name = canonical.into_os_string();
    name.push(".lock");
    Ok(PathBuf::from(name))
}

fn open_store_lock(
    path: &Path,
    name: &Path,
    exclusive: bool,
    create: bool,
) -> Result<Option<std::fs::File>, String> {
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = match options.open(name) {
        Ok(file) => file,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("store_lock: {}: {error}", path.display())),
    };
    let result = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    result.map_err(|error| format!("store_in_use: {}: {error}", path.display()))?;
    Ok(Some(file))
}

/// A session's newest view decisions, oldest first: the
/// [`VIEW_DECISIONS_IN_MEMORY`] a session holds in memory. A record that no
/// longer parses is left out.
pub(crate) fn newest_view_decisions(
    connection: &Connection,
    key: &SessionRef,
) -> rusqlite::Result<Vec<serde_json::Value>> {
    let mut statement = connection.prepare_cached(
        "SELECT record FROM view_decisions WHERE runner = ?1 AND harness = ?2 AND session = ?3
          ORDER BY view_version DESC LIMIT ?4",
    )?;
    let rows = statement.query_map(
        params![
            key.runner,
            key.harness,
            key.session,
            bind_unsigned(VIEW_DECISIONS_IN_MEMORY)?
        ],
        |row| row.get::<_, String>(0),
    )?;
    let mut records = Vec::new();
    for text in rows {
        if let Ok(record) = serde_json::from_str(&text?) {
            records.push(record);
        }
    }
    records.reverse();
    Ok(records)
}

/// The stored record of one view of the session, if the store keeps it.
pub(crate) fn view_decision(
    connection: &Connection,
    key: &SessionRef,
    version: u64,
) -> rusqlite::Result<Option<serde_json::Value>> {
    let text: Option<String> = connection
        .prepare_cached(
            "SELECT record FROM view_decisions
              WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND view_version = ?4",
        )?
        .query_row(
            params![
                key.runner,
                key.harness,
                key.session,
                bind_unsigned(version)?
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}

/// When the oldest view decision of the session kept from `since_ms` on was
/// made.
pub(crate) fn oldest_view_decision_at(
    connection: &Connection,
    key: &SessionRef,
    since_ms: u64,
) -> rusqlite::Result<Option<u64>> {
    connection.query_row(
        "SELECT MIN(at_ms) FROM view_decisions
          WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND at_ms >= ?4",
        params![
            key.runner,
            key.harness,
            key.session,
            bind_unsigned(since_ms)?
        ],
        |row| read_optional_unsigned(row, 0),
    )
}

/// When each of the messages `mids` was written, as `key`'s session saved it
/// ([`Store::message_times`]), a time of 0 included. One query for all.
pub(crate) fn saved_message_times(
    connection: &Connection,
    key: &SessionRef,
    mids: &[&str],
) -> rusqlite::Result<std::collections::HashMap<String, u64>> {
    let wanted = serde_json::json!(mids).to_string();
    let mut statement = connection.prepare_cached(
        "SELECT message_id, at_ms FROM app_read_message_index
          WHERE runner = ?1 AND harness = ?2 AND session = ?3
            AND message_id IN (SELECT value FROM json_each(?4))",
    )?;
    let rows = statement.query_map(
        params![key.runner, key.harness, key.session, wanted],
        |row| Ok((row.get(0)?, read_unsigned(row, 1)?)),
    )?;
    rows.collect()
}

/// Delete every view decision older than [`VIEW_DECISION_RETENTION_MS`].
fn prune_view_decisions(connection: &Connection, now_ms: u64) -> rusqlite::Result<usize> {
    connection.execute(
        "DELETE FROM view_decisions WHERE at_ms < ?1",
        params![bind_unsigned(
            now_ms.saturating_sub(VIEW_DECISION_RETENTION_MS)
        )?],
    )
}

/// Write `writes`, the view decision records of `key` that changed, inside
/// the caller's transaction, and with `prune` delete every expired one. How
/// many rows were new and how many were updated.
fn write_view_decisions(
    connection: &Connection,
    key: &SessionRef,
    writes: &[(DecisionWrite, &serde_json::Value)],
    prune: bool,
) -> rusqlite::Result<(u64, u64)> {
    let (mut inserted, mut updated) = (0, 0);
    let mut insert = connection.prepare_cached(
        "INSERT INTO view_decisions (runner, harness, session, view_version, at_ms, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (runner, harness, session, view_version)
         DO UPDATE SET at_ms = excluded.at_ms, record = excluded.record",
    )?;
    let mut update = connection.prepare_cached(
        "UPDATE view_decisions SET record = ?5
          WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND view_version = ?4",
    )?;
    for (write, record) in writes {
        let Some(version) = record["view_version"].as_u64() else {
            continue;
        };
        let version = bind_unsigned(version)?;
        let text = record.to_string();
        match write {
            DecisionWrite::Offered => {
                inserted += insert.execute(params![
                    key.runner,
                    key.harness,
                    key.session,
                    version,
                    bind_unsigned(record["at_ms"].as_u64().unwrap_or(0))?,
                    text
                ])? as u64;
            }
            DecisionWrite::StatusChanged => {
                updated +=
                    update.execute(params![key.runner, key.harness, key.session, version, text])?
                        as u64;
            }
        }
    }
    if prune {
        prune_view_decisions(connection, crate::app_read::now_ms())?;
    }
    Ok((inserted, updated))
}

/// Version 7: give each record of the per-session decision lists its own
/// `view_decisions` row, with every field it had, then drop the lists. A
/// list that is not JSON, and a record with no view version to key it by,
/// is skipped with a warning: no read could find it by version anyway. When
/// a list names a version twice, its later record, the newer one, is kept.
fn migrate_view_decisions(connection: &Connection) -> rusqlite::Result<()> {
    let lists: Vec<(SessionRef, String)> = connection
        .prepare("SELECT runner, harness, session, decisions FROM app_read_decisions")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok((
                        SessionRef::new(
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ),
                        row.get(3)?,
                    ))
                })?
                .collect()
        })?;
    let mut insert = connection.prepare(
        "INSERT INTO view_decisions (runner, harness, session, view_version, at_ms, record)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (runner, harness, session, view_version)
             DO UPDATE SET at_ms = excluded.at_ms, record = excluded.record",
    )?;
    for (key, text) in lists {
        let records: Vec<serde_json::Value> = match serde_json::from_str(&text) {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(
                    session = %key.session,
                    %error,
                    "ck-mc: session: skipping saved view decisions that do not parse"
                );
                continue;
            }
        };
        let mut unkeyed = 0;
        for record in records {
            let Some(version) = record["view_version"].as_u64() else {
                unkeyed += 1;
                continue;
            };
            let version = bind_unsigned(version)?;
            let at_ms = bind_unsigned(record["at_ms"].as_u64().unwrap_or(0))?;
            insert.execute(params![
                key.runner,
                key.harness,
                key.session,
                version,
                at_ms,
                record.to_string()
            ])?;
        }
        if unkeyed > 0 {
            tracing::warn!(
                session = %key.session,
                skipped_count = %unkeyed,
                "ck-mc: session: skipping saved view decisions with no view version"
            );
        }
    }
    drop(insert);
    connection.execute_batch("DROP TABLE app_read_decisions;")
}

fn open_sessions_file(path: &Path) -> rusqlite::Result<Connection> {
    crate::sqlite_checkpoint::open_sessions(path, rusqlite::OpenFlags::default())
}

pub(crate) struct SessionsOpen {
    lease: Option<std::fs::File>,
    connection: Connection,
    version: u32,
}

fn sessions_error(path: &Path) -> impl Fn(rusqlite::Error) -> StartupError + '_ {
    move |error| {
        StoreFile::Sessions.sqlite(error, |error| format!("store {}: {error}", path.display()))
    }
}

impl SessionsOpen {
    /// Validate an existing file before migrations or routine writes to either store.
    pub(crate) fn existing(path: &Path) -> Result<Option<Self>, StartupError> {
        if !path
            .try_exists()
            .map_err(|error| format!("store {}: {error}", path.display()))?
        {
            return Ok(None);
        }
        Self::read(path, false).map(Some)
    }

    /// Whether the file holds a chat. A file from before its first start has
    /// finished has no table of them yet.
    pub(crate) fn has_chats(&self) -> rusqlite::Result<bool> {
        self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'sessions')",
            [],
            |row| row.get(0),
        ).and_then(|table: bool| {
            if !table {
                return Ok(false);
            }
            self.connection
                .query_row("SELECT EXISTS (SELECT 1 FROM sessions)", [], |row| row.get(0))
        })
    }

    fn read(path: &Path, create: bool) -> Result<Self, StartupError> {
        let lease = open_store_lock(path, &store_lock_path(path)?, false, create)?;
        let connection = if create {
            open_sessions_file(path)
        } else {
            crate::sqlite_checkpoint::open_sessions(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            )
        }
        .map_err(sessions_error(path))?;
        crate::sqlite_checkpoint::keep_found_log(&connection).map_err(sessions_error(path))?;
        #[cfg(test)]
        let connection =
            crate::harness_switch::rehearsal_tests::timing::attach_on_open(connection, path);
        let version = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(sessions_error(path))?;
        // The version reads the header. Also read the schema before switching
        // journal modes, so a bad schema page does not leave new sidecars.
        connection
            .query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
            .map_err(sessions_error(path))?;
        Ok(Self {
            lease,
            connection,
            version,
        })
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, String> {
        let store = Self::open_for_start(
            path,
            SessionsOpen::existing(path).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        store.opened_for_good().map_err(|error| error.to_string())?;
        Ok(store)
    }

    /// The store turned out to be usable. Until then a log that was there
    /// before stays as it is, see [`crate::sqlite_checkpoint::keep_found_log`].
    pub(crate) fn opened_for_good(&self) -> rusqlite::Result<()> {
        crate::sqlite_checkpoint::merge_log_at_close(&self.lock())
    }

    /// The start calls [`Self::opened_for_good`] when it has read what it needs.
    pub(crate) fn open_for_start(
        path: &Path,
        prepared: Option<SessionsOpen>,
    ) -> Result<Self, StartupError> {
        Self::open_with_maintenance(path, true, prepared)
    }

    pub(crate) fn open_for_restore(path: &Path) -> Result<Self, String> {
        // A retry can open a destination that already holds kept chats, and
        // an old store may be opened in its private migration copy. Preserve
        // the runner's decisions in both; ordinary starts still prune them.
        let store = Self::open_for_restore_typed(path).map_err(|error| error.to_string())?;
        store.opened_for_good().map_err(|error| error.to_string())?;
        Ok(store)
    }

    pub(crate) fn open_for_restore_typed(path: &Path) -> Result<Self, StartupError> {
        Self::open_with_maintenance(path, false, SessionsOpen::existing(path)?)
    }

    fn open_with_maintenance(
        path: &Path,
        serving: bool,
        prepared: Option<SessionsOpen>,
    ) -> Result<Self, StartupError> {
        let SessionsOpen {
            mut lease,
            mut connection,
            version,
        } = match prepared {
            Some(prepared) => prepared,
            None => SessionsOpen::read(path, true)?,
        };
        let with_path = sessions_error(path);
        let sqlite = |error| StoreFile::Sessions.sqlite(error, |error| error.to_string());
        let ahead_usable = serving
            && schema_compat::compare_for_start(
                &connection,
                schema_compat::SESSIONS,
                i64::from(version),
                SCHEMA_VERSION,
            )
            .map_err(&with_path)?
                == Compatibility::AheadUsable;
        if version > SCHEMA_VERSION && !ahead_usable {
            return Err(format!(
                "store_too_new: {} has schema version {version}; this ck-mc supports {SCHEMA_VERSION}",
                path.display()
            ).into());
        }
        if lease.is_none() {
            lease = Some(lock_store(path, false)?);
        }
        // `synchronous` stays at SQLite's default, FULL, which syncs the disk
        // at every commit. `mc.db` uses NORMAL, where a power cut may take
        // the last commits: here those can hold a removal or a "Summarize
        // history" the person asked for and was told is accepted, and nothing
        // else records it. So the commits are kept few instead (see
        // `save_with_decisions`).
        //
        // Let the next job retry a busy write instead of blocking an executor
        // thread shared by other sessions.
        connection.busy_timeout(Duration::ZERO).map_err(sqlite)?;
        connection
            .execute_batch("PRAGMA journal_mode = WAL;")
            .map_err(&with_path)?;
        if ahead_usable {
            prune_view_decisions(&connection, crate::app_read::now_ms()).map_err(&with_path)?;
            schema_compat::log_ahead("sessions.db", SCHEMA_VERSION, i64::from(version));
            return Ok(Self::from_connection(
                path,
                connection,
                lease.expect("store is locked"),
                version,
            ));
        }
        let tx = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(&with_path)?;
        tx
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS sessions (
                     runner TEXT NOT NULL,
                     harness TEXT NOT NULL,
                     session TEXT NOT NULL,
                     state TEXT NOT NULL,
                     PRIMARY KEY (runner, harness, session)
                 );
                 CREATE TABLE IF NOT EXISTS head_murals (
                     runner TEXT NOT NULL,
                     harness TEXT NOT NULL,
                     session TEXT NOT NULL,
                     content_hash TEXT NOT NULL,
                     png BLOB NOT NULL,
                     PRIMARY KEY (runner, harness, session)
                 );
                  CREATE TABLE IF NOT EXISTS app_read_message_index (
                      runner TEXT NOT NULL,
                      harness TEXT NOT NULL,
                      session TEXT NOT NULL,
                      message_id TEXT NOT NULL,
                      ordinal INTEGER NOT NULL,
                      at_ms INTEGER NOT NULL,
                      PRIMARY KEY (runner, harness, session, message_id)
                  );
                  CREATE INDEX IF NOT EXISTS app_read_message_ordinals ON app_read_message_index(runner, harness, session, ordinal);
                  CREATE TABLE IF NOT EXISTS memory_contexts (
                     runner TEXT NOT NULL,
                     harness TEXT NOT NULL,
                     session TEXT NOT NULL,
                     context TEXT NOT NULL,
                     PRIMARY KEY (runner, harness, session)
                 );",
            )
            .map_err(&with_path)?;
        tx
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS state_texts (id TEXT PRIMARY KEY, text TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS state_text_refs (runner TEXT,harness TEXT,session TEXT,id TEXT,PRIMARY KEY(runner,harness,session,id));
                 CREATE INDEX IF NOT EXISTS state_text_refs_id ON state_text_refs(id);",
            )
            .map_err(sqlite)?;
        if version < 4 {
            crate::store_text::migrate(&tx)?;
        }
        tx.execute_batch(crate::app_read::persistence::SCHEMA)
            .map_err(sqlite)?;
        if version < 7 {
            tx.execute_batch(LEGACY_DECISIONS_SCHEMA).map_err(sqlite)?;
        }
        tx.execute_batch(VIEW_DECISIONS_SCHEMA).map_err(sqlite)?;
        if version < 5 {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS app_read_snapshots (runner TEXT NOT NULL,harness TEXT NOT NULL,session TEXT NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(runner,harness,session));").map_err(sqlite)?;
            crate::app_read::persistence::migrate(&tx).map_err(sqlite)?;
        }
        if version < 7 {
            migrate_view_decisions(&tx).map_err(sqlite)?;
        }
        if version < 8 {
            crate::app_read::persistence::migrate_compact_rows(&tx)?;
        }
        if serving {
            prune_view_decisions(&tx, crate::app_read::now_ms()).map_err(&with_path)?;
        }
        tx.execute_batch(OWNER_ANSWERS_SCHEMA).map_err(sqlite)?;
        let migrate = || -> rusqlite::Result<()> {
            for migration in MIGRATIONS.iter().filter(|m| m.step.version > version) {
                tx.execute_batch(migration.sql)?;
                if migration.step.harmless.is_none() {
                    schema_compat::record_needed(
                        &tx,
                        schema_compat::SESSIONS,
                        migration.step.version,
                    )?;
                }
                tx.pragma_update(None, "user_version", migration.step.version)?;
            }
            tx.commit()
        };
        migrate().map_err(with_path)?;
        Ok(Self::from_connection(
            path,
            connection,
            lease.expect("store is locked"),
            SCHEMA_VERSION,
        ))
    }

    /// Open an already initialized store for an offline translated move.
    /// Neither migrations nor routine startup maintenance may run before
    /// the two-store move has passed preflight.
    pub fn open_for_move(path: &Path) -> Result<Self, String> {
        let lease = lock_store(path, false)?;
        let connection = crate::sqlite_checkpoint::open_sessions(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .map_err(|error| format!("store {}: {error}", path.display()))?;
        connection
            .busy_timeout(Duration::ZERO)
            .map_err(|error| error.to_string())?;
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|error| format!("store {}: {error}", path.display()))?;
        if version > SCHEMA_VERSION {
            return Err(format!("store_too_new: {} has schema version {version}; this ck-mc supports {SCHEMA_VERSION}", path.display()));
        }
        if version != SCHEMA_VERSION {
            return Err(format!("move_store_version_mismatch: {} has schema version {version}; required {SCHEMA_VERSION}; start the module once on this build before moving", path.display()));
        }
        Ok(Self::from_connection(path, connection, lease, version))
    }

    fn from_connection(
        path: &Path,
        connection: Connection,
        lease: std::fs::File,
        found_schema_version: u32,
    ) -> Self {
        Self {
            found_schema_version,
            last_saved: Mutex::new(None),
            app_read: None,
            text_cache: Mutex::new(Default::default()),
            #[cfg(test)]
            legacy_v3: false,
            #[cfg(test)]
            write_max_ns: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            snapshot_writes: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            index_writes: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            decision_inserts: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            decision_updates: std::sync::atomic::AtomicU64::new(0),
            decisions_pruned: Mutex::new(std::time::Instant::now()),
            save_fence: std::sync::OnceLock::new(),
            connection: Mutex::new(connection),
            _lease: lease,
            path: path.to_owned(),
        }
    }

    /// Make every session save through this store ask `allowed` first. The
    /// module sets it once on the store that serves chats, from its move
    /// gate, so a worker that was already running when a move took its chat
    /// cannot write over the state the mover saves. A mover opens its own
    /// store, which has no fence.
    pub(crate) fn set_save_fence(&self, allowed: SaveFence) {
        let _ = self.save_fence.set(allowed);
    }

    fn fence(&self, key: &SessionRef) -> Result<(), String> {
        match self.save_fence.get() {
            Some(allowed) if !allowed(key) => Err(format!(
                "{SAVE_FENCED}: chat {}/{} is held by a move on this computer; its state is not saved",
                key.harness, key.session
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn notify_saves(&mut self, app_read: crate::app_read::AppRead) {
        self.app_read = Some(app_read);
    }

    /// Detect occupied destination keys without decoding state. Malformed
    /// state and auxiliary-only rows must not be overwritten by a move.
    pub fn has_rows(&self, key: &SessionRef) -> Result<bool, String> {
        let connection = self.lock();
        for table in session_tables(&connection).map_err(|e| e.to_string())? {
            let table = table.replace('"', "\"\"");
            let exists: bool=connection.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM \"{table}\" WHERE runner=?1 AND harness=?2 AND session=?3)"),
                params![key.runner,key.harness,key.session],|row|row.get(0),
            ).map_err(|e|e.to_string())?;
            if exists {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every row this store holds for the session, per table, with the
    /// long texts its state refers to: what a move's undo image keeps of it.
    /// A blob is written as `{"blob": <hex>}`.
    pub fn session_rows(&self, key: &SessionRef) -> Result<serde_json::Value, String> {
        use rusqlite::types::ValueRef;
        use serde_json::{json, Map, Value};
        let connection = self.lock();
        let mut tables = Map::new();
        for table in session_tables(&connection).map_err(|e| e.to_string())? {
            let quoted = table.replace('"', "\"\"");
            let mut statement = connection
                .prepare(&format!(
                    "SELECT * FROM \"{quoted}\" WHERE runner=?1 AND harness=?2 AND session=?3"
                ))
                .map_err(|e| e.to_string())?;
            let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
            let rows = statement
                .query_map(params![key.runner, key.harness, key.session], |row| {
                    let mut object = Map::new();
                    for (index, name) in names.iter().enumerate() {
                        let value = match row.get_ref(index)? {
                            ValueRef::Null => Value::Null,
                            ValueRef::Integer(number) => number.into(),
                            ValueRef::Real(number) => number.into(),
                            ValueRef::Text(text) => String::from_utf8_lossy(text).into(),
                            ValueRef::Blob(blob) => json!({
                                "blob": blob.iter().map(|byte| format!("{byte:02x}")).collect::<String>()
                            }),
                        };
                        object.insert(name.clone(), value);
                    }
                    Ok(Value::Object(object))
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            if !rows.is_empty() {
                tables.insert(table, Value::Array(rows));
            }
        }
        let mut texts = connection
            .prepare(
                "SELECT t.id, t.text FROM state_texts t JOIN state_text_refs r ON r.id = t.id
                 WHERE r.runner=?1 AND r.harness=?2 AND r.session=?3 ORDER BY t.id",
            )
            .map_err(|e| e.to_string())?;
        let texts = texts
            .query_map(params![key.runner, key.harness, key.session], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Value::String(row.get::<_, String>(1)?),
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Map<_, _>, _>>()
            .map_err(|e| e.to_string())?;
        if !texts.is_empty() {
            tables.insert("state_texts".to_owned(), Value::Object(texts));
        }
        Ok(Value::Object(tables))
    }

    /// Delete every row this store holds for the session, in one
    /// transaction, with the long texts no other session refers to. A move
    /// does this when it installs another machine's copy of the session:
    /// what was kept here describes views of the rows the install replaced.
    /// The store's memory of its last save and of the texts it wrote is
    /// dropped too, since both may name rows that are gone.
    pub fn clear_session(&self, key: &SessionRef) -> Result<(), String> {
        self.clear_session_counted(key).map(|_| ())
    }

    /// [`Self::clear_session`], returning how many rows went.
    pub(crate) fn clear_session_counted(&self, key: &SessionRef) -> Result<u64, String> {
        self.clear_session_with(key, false)
    }

    /// [`Self::clear_session_counted`] with SQLite's `secure_delete` on for
    /// the clear, as a retire clears a deleted chat: the rows' bytes, and a
    /// page the clear frees, are overwritten with zeros rather than left in
    /// the file, where the chat's text could be read back. The setting is
    /// restored to what it was afterwards, also when the clear fails.
    pub(crate) fn clear_session_overwriting(&self, key: &SessionRef) -> Result<u64, String> {
        self.clear_session_with(key, true)
    }

    fn clear_session_with(&self, key: &SessionRef, overwrite: bool) -> Result<u64, String> {
        let mut saved = lock_memory(&self.last_saved);
        let mut cached = lock_memory(&self.text_cache);
        let mut connection = self.lock();
        let removed = if overwrite {
            let before: i64 = connection
                .pragma_query_value(None, "secure_delete", |row| row.get(0))
                .map_err(|e| e.to_string())?;
            connection
                .pragma_update(None, "secure_delete", 1)
                .map_err(|e| e.to_string())?;
            let cleared = clear_rows(&mut connection, key);
            let restored = connection
                .pragma_update(None, "secure_delete", before)
                .map_err(|e| e.to_string());
            let cleared = cleared?;
            restored?;
            cleared
        } else {
            clear_rows(&mut connection, key)?
        };
        if saved.as_ref().is_some_and(|last| last.key == *key) {
            *saved = None;
        }
        *cached = Default::default();
        Ok(removed)
    }

    /// The chats this store holds with chat id `session`, under any runner
    /// and harness, in any per-session table: `(runner, harness)`.
    /// The tables of this store that this build does not know, by exact name
    /// ([`crate::retire::decide::unknown_tables_in`]).
    pub(crate) fn unknown_tables(&self) -> Result<Vec<String>, String> {
        crate::retire::decide::unknown_tables_in(&self.lock(), "sessions")
            .map_err(|e| e.to_string())
    }

    /// Try once, without waiting for any lock, to empty this store's
    /// write-ahead log ([`crate::retire::wal::try_reset`]).
    pub(crate) fn reset_log(&self) -> Result<crate::retire::wal::Reset, String> {
        crate::retire::wal::try_reset(&self.lock())
    }

    pub(crate) fn session_holders(&self, session: &str) -> Result<Vec<(String, String)>, String> {
        let connection = self.lock();
        let found = (|| {
            let mut holders = BTreeSet::<(String, String)>::new();
            for table in session_tables(&connection)? {
                let quoted = table.replace('"', "\"\"");
                let mut statement = connection.prepare_cached(&format!(
                    "SELECT DISTINCT runner, harness FROM \"{quoted}\" WHERE session=?1"
                ))?;
                for holder in statement.query_map(params![session], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })? {
                    holders.insert(holder?);
                }
            }
            rusqlite::Result::Ok(holders.into_iter().collect::<Vec<_>>())
        })();
        found.map_err(|error: rusqlite::Error| error.to_string())
    }

    /// List possible ids using the same tables as the retirement holder check.
    pub(crate) fn known_chat_ids(
        &self,
        harness: &str,
        after: &str,
    ) -> rusqlite::Result<BTreeSet<String>> {
        let conn = self.lock();
        let mut ids = BTreeSet::new();
        for table in session_tables(&conn)? {
            let table = crate::move_batches::quoted(&table);
            let sql =
                format!("SELECT DISTINCT session FROM {table} WHERE harness=?1 AND session>?2");
            for id in conn
                .prepare_cached(&sql)?
                .query_map(params![harness, after], |row| row.get::<_, String>(0))?
            {
                ids.insert(id?);
            }
        }
        Ok(ids)
    }

    /// Include personal chats without a project: their observations are
    /// still private. Only a store read failure stops the entire scan.
    pub(crate) fn personal_nightly_chats(
        &self,
    ) -> rusqlite::Result<std::collections::HashMap<SessionRef, PersonalNightlyChat>> {
        use rusqlite::types::ValueRef;

        #[derive(Deserialize)]
        struct SavedScope {
            chat_scope: Option<crate::route::ChatScope>,
            setup_scope: Option<SetupScope>,
        }

        let conn =
            Connection::open_with_flags(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut query = conn.prepare(
            "SELECT s.harness, s.session, s.state,
                    coalesce((SELECT i.at_ms FROM app_read_message_index i
                               WHERE i.runner = s.runner AND i.harness = s.harness AND i.session = s.session
                               ORDER BY i.ordinal DESC LIMIT 1), 0)
               FROM sessions s WHERE s.runner = ?1",
        )?;
        let owner = crate::route::PERSONAL_OWNER;
        let mut rows = query.query([owner])?;
        let mut chats = std::collections::HashMap::new();
        while let Some(row) = rows.next()? {
            let scope = match row.get_ref(2)? {
                ValueRef::Text(text) if text.trim_ascii_start().starts_with(b"{") => {
                    serde_json::from_slice::<SavedScope>(text).ok()
                }
                _ => None,
            };
            let chat = match scope {
                None => PersonalNightlyChat::Damaged,
                Some(SavedScope {
                    chat_scope: Some(scope),
                    setup_scope,
                }) if scope.personal => match row.get_ref(3)? {
                    ValueRef::Integer(at) => PersonalNightlyChat::Identified {
                        project: scope.project_id,
                        folder: setup_scope.and_then(|scope| {
                            scope
                                .workdir
                                .or_else(|| scope.project.map(|project| project.root))
                        }),
                        at,
                    },
                    _ => PersonalNightlyChat::Damaged,
                },
                Some(_) => continue,
            };
            let key = SessionRef::new(owner, row.get::<_, String>(0)?, row.get::<_, String>(1)?);
            chats.insert(key, chat);
        }
        Ok(chats)
    }

    pub(crate) fn known_chat_keys(&self) -> rusqlite::Result<mc_db::chat_sources::Keys> {
        let conn =
            Connection::open_with_flags(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut query = conn.prepare("SELECT DISTINCT harness, session FROM sessions")?;
        let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    /// The state saved for `key`, `None` only when the store has no row of
    /// it. Whoever saves the chat's state later must have started from this
    /// answer, or from [`Self::restore_state`]'s.
    pub fn read_state(&self, key: &SessionRef) -> Result<Option<Durable>, LoadError> {
        saved_state::read(&self.lock(), key)
    }

    /// [`Self::read_state`] for readers that never save what they read. A
    /// damaged row answers with the members that still decode, as the chat's
    /// next start will take them; `Err` when the store could not be read.
    pub(crate) fn peek_state(&self, key: &SessionRef) -> Result<Option<Durable>, String> {
        LoadError::kept(self.read_state(key)).map_err(|fault| fault.why)
    }

    /// The state a chat starts from: [`Self::read_state`], and a row that
    /// can never be decoded is first copied unchanged to `unreadable_states`,
    /// with the texts it refers to, so the chat can go on without the only
    /// copy being overwritten. The chat keeps the members that still decode.
    /// `Err` when the store could not be read, or the copy not be made; the
    /// chat must then wait, and nothing may be saved for it.
    pub(crate) fn restore_state(&self, key: &SessionRef) -> Result<Option<Durable>, StoreFault> {
        match self.read_state(key) {
            Ok(state) => Ok(state),
            Err(LoadError::Unread(fault)) => Err(fault),
            Err(LoadError::Undecodable(_)) => self.set_state_aside(key),
        }
    }

    fn set_state_aside(&self, key: &SessionRef) -> Result<Option<Durable>, StoreFault> {
        self.fence(key).map_err(|why| StoreFault {
            why,
            damaged: false,
        })?;
        let mut saved = lock_memory(&self.last_saved);
        let mut cached = lock_memory(&self.text_cache);
        let mut connection = self.lock();
        let set_aside = saved_state::set_aside(&mut connection, key)?;
        // Both may name rows that have just changed or are known to be gone.
        if saved.as_ref().is_some_and(|last| last.key == *key) {
            *saved = None;
        }
        *cached = Default::default();
        Ok(set_aside)
    }

    /// Whether `key` may have a saved state. True also when the store could
    /// not say: the chat's worker then finds out before it does anything.
    pub(crate) fn may_have_state(&self, key: &SessionRef) -> bool {
        self.lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE runner=?1 AND harness=?2 AND session=?3)",
                params![key.runner, key.harness, key.session],
                |row| row.get(0),
            )
            .unwrap_or(true)
    }

    /// The saved state a test expects to be readable.
    #[cfg(test)]
    pub(crate) fn load(&self, key: &SessionRef) -> Option<Durable> {
        self.read_state(key).expect("the saved state can be read")
    }

    pub(crate) fn move_source_cut(
        &self,
        runner: Option<&str>,
        harness: &str,
        session: &str,
    ) -> rusqlite::Result<Option<u64>> {
        let connection = self.lock();
        let read_cut = |row: &rusqlite::Row<'_>| {
            row.get::<_, Option<i64>>(0)?
                .map(|_| read_unsigned(row, 0))
                .transpose()
        };
        if let Some(runner) = runner {
            return connection
                .query_row(
                    "SELECT json_extract(state, '$.cut') FROM sessions
                     WHERE runner=?1 AND harness=?2 AND session=?3",
                    params![runner, harness, session],
                    read_cut,
                )
                .optional()
                .map(Option::flatten);
        }
        // The offline request has no source runner. If more than one has a
        // recorded cut for the name, accept only gaps hidden under all of them.
        connection.query_row(
            &chat_rows::Table::Sessions.select("MIN(json_extract(state, '$.cut'))"),
            params![harness, session],
            read_cut,
        )
    }

    pub(crate) fn move_border_differs(
        &self,
        key: &SessionRef,
        ordinal: u64,
        mid: &str,
    ) -> Result<bool, String> {
        self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM app_read_message_index WHERE runner=?1 AND harness=?2 AND session=?3 AND ordinal=?4 AND message_id!=?5)
                 OR EXISTS(SELECT 1 FROM app_read_messages WHERE runner=?1 AND harness=?2 AND session=?3 AND ordinal=?4 AND message_id!=?5)",
            params![key.runner, key.harness, key.session, bind_unsigned(ordinal).map_err(|error| error.to_string())?, mid], |row| row.get(0),
        ).map_err(|error| error.to_string())
    }

    /// The number and id of each message after `border` this store knows of
    /// the chat, by number: the saved times of the messages the transcript
    /// index let go, and the messages it holds. New messages can be missing
    /// for up to a minute, but an undo is saved at once, so none is of a
    /// message that is gone.
    pub(crate) fn message_numbers_after(
        &self,
        key: &SessionRef,
        border: u64,
    ) -> Result<std::collections::BTreeMap<u64, String>, String> {
        let connection = self.lock();
        let read = || -> rusqlite::Result<_> {
            // Where both name a message, the one the index holds comes last
            // and counts.
            let mut rows = connection.prepare(
                "SELECT ordinal,message_id FROM app_read_message_index WHERE runner=?1 AND harness=?2 AND session=?3 AND ordinal>?4
                 UNION ALL
                 SELECT ordinal,message_id FROM app_read_messages WHERE runner=?1 AND harness=?2 AND session=?3 AND ordinal>?4",
            )?;
            let rows = rows.query_map(
                params![key.runner, key.harness, key.session, bind_unsigned(border)?],
                |row| Ok((read_unsigned(row, 0)?, row.get(1)?)),
            )?;
            rows.collect()
        };
        read().map_err(|error| error.to_string())
    }

    /// Whether a "Summarize history" may still be waiting in the saved state.
    /// True also when the store could not say, so a stop is not dropped: the
    /// chat's worker keeps it until the state can be read.
    pub(crate) fn may_have_wrapup_target(&self, key: &SessionRef) -> bool {
        self.lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE runner=?1 AND harness=?2 AND session=?3
                   AND json_type(state, '$.wrapup_target') = 'object')",
                params![key.runner, key.harness, key.session],
                |row| row.get(0),
            )
            .unwrap_or(true)
    }

    /// The chats whose "Summarize history" an earlier process left unfinished.
    /// A row that is not JSON is passed over: read as JSON it would fail the
    /// whole query, and no chat's work would resume.
    pub(crate) fn saved_wrapups(path: &Path) -> rusqlite::Result<Vec<SessionRef>> {
        let connection =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut query = connection.prepare(
            "SELECT runner, harness, session FROM sessions
             WHERE CASE WHEN json_valid(state)
                        THEN json_type(state, '$.wrapup_target') = 'object'
                         AND json_extract(state, '$.wrapup_retry.stopped') = 0
                        ELSE 0 END",
        )?;
        let rows = query.query_map([], |row| {
            Ok(SessionRef::new(
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.collect()
    }

    pub(crate) fn stop_restored_wrapups(
        &self,
        now: i64,
        reminder_floor: u64,
    ) -> rusqlite::Result<usize> {
        crate::restore::stop_saved_wrapups(&mut self.lock(), now, reminder_floor)
    }

    pub(crate) fn with_connection_for_restore<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> T,
    ) -> T {
        work(&mut self.lock())
    }

    pub fn save(&self, key: &SessionRef, state: &Durable) -> Result<(), String> {
        self.save_with_decisions(key, state, &[]).map(|_| ())
    }

    /// [`Self::save`], with the view decisions that changed in the same step
    /// ([`Self::save_app_decisions`]) in the same transaction, since every
    /// commit of this store syncs the disk. The state is saved even when the
    /// decisions can't be written; the inner result says whether they were.
    pub(crate) fn save_with_decisions(
        &self,
        key: &SessionRef,
        state: &Durable,
        decisions: &[(DecisionWrite, &serde_json::Value)],
    ) -> Result<Result<(), String>, String> {
        self.fence(key)?;
        self.save_state(key, state, None, false, decisions)
            .map(|saved| saved.decisions)
    }

    pub(crate) fn save_cold_stop(&self, key: &SessionRef, state: &Durable) -> Result<(), String> {
        self.fence(key)?;
        self.save_state(key, state, None, true, &[]).map(|_| ())
    }

    /// [`Self::save`] for the one writer that holds the chat's name itself.
    /// The offline app move writes through the store that serves chats, whose
    /// fence refuses every save of a chat while the move holds it.
    pub(crate) fn save_held(&self, key: &SessionRef, state: &Durable) -> Result<(), String> {
        self.save_state(key, state, None, false, &[]).map(|_| ())
    }

    /// Swap a staged offline copy into place, or reverse that swap. The
    /// presence of the source state makes either replay a no-op after commit.
    pub(crate) fn swap_held(
        &self,
        source: &SessionRef,
        current: &SessionRef,
        displaced: &str,
        destination: &str,
    ) -> rusqlite::Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE runner=?1 AND harness=?2 AND session=?3)",
            params![source.runner, source.harness, source.session],
            |row| row.get(0),
        )?;
        if exists {
            tx.pragma_update(None, "defer_foreign_keys", true)?;
            for table in session_tables(&tx)? {
                let table = crate::move_batches::quoted(&table);
                let sql = format!(
                    "UPDATE {table} SET session=?4 WHERE runner=?1 AND harness=?2 AND session=?3"
                );
                tx.execute(
                    &sql,
                    params![current.runner, current.harness, current.session, displaced],
                )?;
                tx.execute(
                    &sql,
                    params![source.runner, source.harness, source.session, destination],
                )?;
            }
        }
        tx.commit()
    }

    /// False means the stored row no longer carries this move's receipt.
    /// Neither the saved state nor its text references changed.
    pub(crate) fn save_for_move(&self, key: &SessionRef, state: &Durable) -> Result<bool, String> {
        let receipt = state
            .move_reply
            .as_ref()
            .expect("name-changing moves save a receipt");
        self.save_state(key, state, Some(&receipt.checksum), false, &[])
            .map(|saved| saved.owns_row)
    }

    pub(crate) fn has_move_receipt(
        &self,
        key: &SessionRef,
        checksum: &str,
    ) -> Result<bool, String> {
        self.lock().query_row(
            "SELECT CASE WHEN json_valid(state) THEN json_extract(state,'$.move_reply.checksum') IS ?4 ELSE 0 END
             FROM sessions WHERE runner=?1 AND harness=?2 AND session=?3",
            params![key.runner, key.harness, key.session, checksum],
            |row| row.get::<_, bool>(0),
        ).optional().map(|value| value.unwrap_or(false)).map_err(|error| error.to_string())
    }

    fn save_state(
        &self,
        key: &SessionRef,
        state: &Durable,
        move_checksum: Option<&str>,
        cold_stop: bool,
        decisions: &[(DecisionWrite, &serde_json::Value)],
    ) -> Result<SavedState, String> {
        let _timing = crate::notice_cost_timing::span("store.save");
        // The state is stored already, so the decisions go on their own.
        let decisions_alone = || SavedState {
            owns_row: true,
            decisions: if decisions.is_empty() {
                Ok(())
            } else {
                self.save_app_decisions(key, decisions)
            },
        };
        let mut saved = lock_memory(&self.last_saved);
        if move_checksum.is_none()
            && saved
                .as_ref()
                .is_some_and(|last| last.key == *key && last.state == *state)
        {
            return Ok(decisions_alone());
        }
        let mut cached = lock_memory(&self.text_cache);
        let mut next_cache = cached.clone();
        #[cfg(test)]
        let legacy = self.legacy_v3;
        #[cfg(not(test))]
        let legacy = false;
        let (text, texts, used) = if legacy {
            (
                serde_json::to_string(state).expect("legacy state serializes"),
                vec![],
                BTreeSet::new(),
            )
        } else {
            crate::store_text::encode(state, &mut next_cache)
        };
        let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        let last = LastSaved {
            key: key.clone(),
            state: state.clone(),
            text: digest,
        };
        // A stop made without the chat's worker also tells the apps below, so
        // it goes on even when the row would stay as it is.
        if move_checksum.is_none()
            && !cold_stop
            && saved
                .as_ref()
                .is_some_and(|last| last.key == *key && last.text == digest)
        {
            *saved = Some(last);
            *cached = next_cache;
            return Ok(decisions_alone());
        }
        let mut pruned = (!decisions.is_empty()).then(|| self.lock_decisions_pruned());
        let prune = pruned
            .as_ref()
            .is_some_and(|pruned| pruned.elapsed() >= VIEW_DECISION_PRUNE_EVERY);
        let mut connection = self.lock();
        if move_checksum.is_some() {
            connection
                .busy_timeout(Duration::from_secs(5))
                .map_err(|error| error.to_string())?;
        }
        #[cfg(test)]
        if let Some(observe) = BEFORE_SAVE.take() {
            observe(&mut connection);
        }
        // A deferred transaction can first read the text refs and then
        // fail to upgrade that snapshot without honoring SQLite's busy wait.
        let mut transaction = if move_checksum.is_some() {
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        } else {
            connection.transaction()
        }
        .map_err(|error| error.to_string())?;
        if let Some(checksum) = move_checksum {
            // Setup may replace the receipt after a mover sees the chat is
            // still moving, including while it waits for this write lock.
            let owns_row = transaction.query_row(
                "SELECT CASE WHEN json_valid(state) THEN json_extract(state,'$.move_reply.checksum') IS ?4 ELSE 0 END
                 FROM sessions WHERE runner=?1 AND harness=?2 AND session=?3",
                params![key.runner, key.harness, key.session, checksum],
                |row| row.get::<_, bool>(0),
            ).optional().map_err(|error| error.to_string())?;
            if owns_row == Some(false) {
                return Ok(SavedState {
                    owns_row: false,
                    decisions: Ok(()),
                });
            }
        }
        for (id, text) in texts {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO state_texts (id,text) VALUES (?1,?2)",
                    params![id, text],
                )
                .map_err(|e| e.to_string())?;
        }
        let held = {
            let mut stmt = transaction
                .prepare(
                    "SELECT id FROM state_text_refs WHERE runner=?1 AND harness=?2 AND session=?3",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![key.runner, key.harness, key.session], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<BTreeSet<_>, _>>()
                .map_err(|e| e.to_string())?;
            rows
        };
        // The long texts are the summaries and memories at the start of the
        // prompt (the history head), and change only when it is rebuilt.
        // Writing a reference again that is there already would put its table
        // page and both index pages into every save.
        for id in used.difference(&held) {
            transaction
                .execute(
                    "INSERT INTO state_text_refs VALUES (?1,?2,?3,?4)",
                    params![key.runner, key.harness, key.session, id],
                )
                .map_err(|e| e.to_string())?;
        }
        // Only the retiring session's old references need checking. An index
        // on id finds strings still referenced by another session or by the
        // saved state needed if the runner refuses an unconfirmed view.
        for id in held.difference(&used) {
            transaction
                .execute(
                    "DELETE FROM state_text_refs WHERE runner=?1 AND harness=?2 AND session=?3 AND id=?4",
                    params![key.runner, key.harness, key.session, id],
                )
                .map_err(|e| e.to_string())?;
            transaction.execute("DELETE FROM state_texts WHERE id=?1 AND NOT EXISTS (SELECT 1 FROM state_text_refs WHERE id=?1)",[id]).map_err(|e|e.to_string())?;
        }
        #[cfg(test)]
        let started = std::time::Instant::now();
        let result = transaction.execute(
            "INSERT INTO sessions (runner, harness, session, state) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (runner, harness, session) DO UPDATE SET state = excluded.state",
            params![key.runner, key.harness, key.session, text],
        );
        #[cfg(test)]
        self.record_write(started);
        let mut decided = Ok((0, 0));
        let result = result
            .and_then(|_| {
                if !decisions.is_empty() {
                    // In a savepoint: a record that can't be written, which
                    // only the apps miss, must not cost the chat its state.
                    decided = transaction.savepoint().and_then(|point| {
                        let written = write_view_decisions(&point, key, decisions, prune)?;
                        point.commit()?;
                        Ok(written)
                    });
                }
                transaction.commit()
            })
            .map_err(|error| format!("session {}: saving its state failed: {error}", key.session));
        if result.is_ok() {
            *saved = Some(last);
            *cached = next_cache;
            if let Some(app) = &self.app_read {
                if cold_stop {
                    app.cold_summarizer_stopped(
                        key,
                        crate::app_read::summarizer::Projection {
                            saved: state.summarizer_status.clone().unwrap_or_default(),
                            retry: state.wrapup_retry.clone(),
                            ..Default::default()
                        },
                    );
                } else {
                    app.summarizer_saved(key);
                }
            }
        }
        result?;
        let decisions = self.decisions_written(decided);
        if let (Some(pruned), true, true) = (&mut pruned, prune, decisions.is_ok()) {
            **pruned = std::time::Instant::now();
        }
        Ok(SavedState {
            owns_row: true,
            decisions,
        })
    }

    /// A version-three writer for the migration's step-through fixture. State
    /// is populated through save/load, using the old inline JSON representation.
    #[cfg(test)]
    pub fn create_version_three_for_tests(path: &Path) -> Result<Self, String> {
        if path.exists() {
            let conn = Connection::open(path).map_err(|e| e.to_string())?;
            let version: u32 = conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .map_err(|e| e.to_string())?;
            if version > 3 {
                return Err(format!(
                    "store_too_new: schema version {version}; version-three writer supports 3"
                ));
            }
        }
        let mut store = Self::open(path)?;
        store
            .lock()
            .pragma_update(None, "user_version", 3)
            .map_err(|e| e.to_string())?;
        store.legacy_v3 = true;
        Ok(store)
    }

    #[cfg(test)]
    pub(crate) fn save_app_snapshot(
        &self,
        snapshot: &crate::app_read::Snapshot,
    ) -> Result<(), String> {
        self.save_app_checkpoint(
            &snapshot.key,
            &crate::app_read::persistence::Checkpoint::full(snapshot),
        )?;
        let writes: Vec<_> = snapshot
            .decisions
            .iter()
            .map(|record| (DecisionWrite::Offered, record))
            .collect();
        self.save_app_decisions(&snapshot.key, &writes)
    }

    pub(crate) fn save_app_checkpoint(
        &self,
        key: &SessionRef,
        checkpoint: &crate::app_read::persistence::Checkpoint,
    ) -> Result<(), String> {
        self.fence(key)?;
        let mut connection = self.lock();
        #[cfg(test)]
        let started = std::time::Instant::now();
        let result = (|| -> rusqlite::Result<()> {
            let tx = connection.transaction()?;
            checkpoint.write(&tx, key)?;
            tx.commit()
        })();
        #[cfg(test)]
        {
            self.record_write(started);
            self.snapshot_writes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        result
            .map(|_| ())
            .map_err(|error| format!("app checkpoint: {error}"))
    }

    /// The lowest of these consecutive messages that the saved index knows
    /// under another id. `None` when none is, or when the store can't say.
    pub(crate) fn app_index_renamed(
        &self,
        key: &SessionRef,
        entries: &[cortexkit_role_compaction::read::Entry],
    ) -> Option<u64> {
        let (first, last) = (entries.first()?.ordinal, entries.last()?.ordinal);
        let connection = self.lock();
        let read = || -> rusqlite::Result<_> {
            let mut statement = connection.prepare_cached(
                "SELECT ordinal,message_id FROM app_read_message_index
                  WHERE runner=?1 AND harness=?2 AND session=?3 AND ordinal BETWEEN ?4 AND ?5
                  ORDER BY ordinal",
            )?;
            let mut rows = statement.query(params![
                key.runner,
                key.harness,
                key.session,
                bind_unsigned(first)?,
                bind_unsigned(last)?
            ])?;
            while let Some(row) = rows.next()? {
                let ordinal = read_unsigned(row, 0)?;
                let saved = row.get_ref(1)?.as_str()?;
                if entries
                    .get((ordinal - first) as usize)
                    .is_some_and(|entry| entry.mid != saved)
                {
                    return Ok(Some(ordinal));
                }
            }
            Ok(None)
        };
        read().unwrap_or_default()
    }

    pub(crate) fn app_index_tip(&self, key: &SessionRef) -> Option<(u64, String)> {
        self.lock().query_row("SELECT ordinal,message_id FROM app_read_message_index WHERE runner=?1 AND harness=?2 AND session=?3 ORDER BY ordinal DESC LIMIT 1",params![key.runner,key.harness,key.session],|row|Ok((read_unsigned(row, 0)?,row.get(1)?))).optional().unwrap_or_default()
    }

    /// When each of the messages `mids` was written, in milliseconds since
    /// the Unix epoch, as the session saved it for the apps when its index
    /// let the message go. One query for all of them. A message with no
    /// saved time, or a saved time of 0, is left out, as is every message
    /// when the read fails.
    pub(crate) fn message_times(
        &self,
        key: &SessionRef,
        mids: &[&str],
    ) -> std::collections::HashMap<String, u64> {
        if mids.is_empty() {
            return Default::default();
        }
        let mut times = saved_message_times(&self.lock(), key, mids).unwrap_or_default();
        times.retain(|_, at_ms| *at_ms != 0);
        times
    }

    /// The timed message `near` asks for among the times this session saved
    /// for the messages its index let go ([`saved_time_near`]).
    pub(crate) fn message_time_near(
        &self,
        key: &SessionRef,
        near: crate::summary::dates::Near,
    ) -> Option<(i64, u64)> {
        saved_time_near(
            &self.lock(),
            (&key.runner, &key.harness, &key.session),
            near,
        )
    }

    pub(crate) fn save_app_index(
        &self,
        key: &SessionRef,
        rows: &[crate::app_read::IndexRow],
        reverted_from: Option<u64>,
    ) -> Result<(), String> {
        self.fence(key)?;
        let mut connection = self.lock();
        #[cfg(test)]
        let started = std::time::Instant::now();
        let result = (|| -> rusqlite::Result<()> {
            let tx = connection.transaction()?;
            if let Some(from) = reverted_from {
                tx.execute("DELETE FROM app_read_message_index WHERE runner=?1 AND harness=?2 AND session=?3 AND ordinal>=?4",params![key.runner,key.harness,key.session,bind_unsigned(from)?])?;
            }
            {
                let mut insert=tx.prepare_cached("INSERT INTO app_read_message_index VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(runner,harness,session,message_id) DO UPDATE SET ordinal=excluded.ordinal,at_ms=excluded.at_ms WHERE ordinal<>excluded.ordinal OR at_ms<>excluded.at_ms")?;
                for row in rows {
                    let written = insert.execute(params![
                        key.runner,
                        key.harness,
                        key.session,
                        row.mid,
                        bind_unsigned(row.ordinal)?,
                        bind_unsigned(row.at_ms)?
                    ])?;
                    #[cfg(test)]
                    self.index_writes
                        .fetch_add(written as u64, std::sync::atomic::Ordering::Relaxed);
                    #[cfg(not(test))]
                    let _ = written;
                }
            }
            tx.commit()
        })();
        #[cfg(test)]
        self.record_write(started);
        result.map_err(|error| format!("app message index: {error}"))
    }

    /// The session's newest view decisions, oldest first, as many as a
    /// session holds in memory.
    pub(crate) fn app_decisions(&self, key: &SessionRef) -> Vec<serde_json::Value> {
        newest_view_decisions(&self.lock(), key).unwrap_or_default()
    }

    /// Write the view decision records that changed: a new row for each view
    /// offered, an update of the one row of each view whose status changed.
    /// A record with no view version has no row and is left out. Expired
    /// rows are deleted in the same transaction when the last such deletion
    /// is an hour old.
    pub(crate) fn save_app_decisions(
        &self,
        key: &SessionRef,
        writes: &[(DecisionWrite, &serde_json::Value)],
    ) -> Result<(), String> {
        self.fence(key)?;
        let mut pruned = self.lock_decisions_pruned();
        let prune = pruned.elapsed() >= VIEW_DECISION_PRUNE_EVERY;
        let mut connection = self.lock();
        #[cfg(test)]
        let started = std::time::Instant::now();
        let result = (|| -> rusqlite::Result<(u64, u64)> {
            let tx = connection.transaction()?;
            let written = write_view_decisions(&tx, key, writes, prune)?;
            tx.commit()?;
            Ok(written)
        })();
        #[cfg(test)]
        self.record_write(started);
        let result = self.decisions_written(result);
        if prune && result.is_ok() {
            *pruned = std::time::Instant::now();
        }
        result
    }

    fn lock_decisions_pruned(&self) -> std::sync::MutexGuard<'_, std::time::Instant> {
        self.decisions_pruned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The outcome of a write of view decisions, as its callers take it.
    fn decisions_written(&self, written: rusqlite::Result<(u64, u64)>) -> Result<(), String> {
        #[cfg(test)]
        if let Ok((inserted, updated)) = &written {
            use std::sync::atomic::Ordering::Relaxed;
            self.decision_inserts.fetch_add(*inserted, Relaxed);
            self.decision_updates.fetch_add(*updated, Relaxed);
        }
        written
            .map(|_| ())
            .map_err(|error| format!("app decisions: {error}"))
    }

    /// Keep the mural image the session's history head was last folded
    /// with, so the same bytes can be served again after a restart. One row
    /// per session: a later fold's mural replaces it.
    pub fn save_head_mural(
        &self,
        key: &SessionRef,
        content_hash: &str,
        png: &[u8],
    ) -> Result<(), String> {
        self.fence(key)?;
        self.lock()
            .execute(
                "INSERT INTO head_murals (runner, harness, session, content_hash, png) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (runner, harness, session) DO UPDATE SET content_hash = excluded.content_hash, png = excluded.png",
                params![key.runner, key.harness, key.session, content_hash, png],
            )
            .map(|_| ())
            .map_err(|error| format!("session {}: saving its mural failed: {error}", key.session))
    }

    /// The session's stored mural image, if it is the one with `content_hash`.
    pub fn head_mural(&self, key: &SessionRef, content_hash: &str) -> Option<Vec<u8>> {
        self.lock()
            .query_row(
                "SELECT png FROM head_murals WHERE runner = ?1 AND harness = ?2 AND session = ?3 AND content_hash = ?4",
                params![key.runner, key.harness, key.session, content_hash],
                |row| row.get(0),
            )
            .optional()
            .unwrap_or(None)
    }

    /// The memory context stored for the session, if any.
    /// It is kept apart from [`Durable`] because a session that only calls
    /// tools has one too.
    pub fn memory_context(&self, key: &SessionRef) -> Option<MemoryContext> {
        Self::memory_context_in(&self.lock(), key)
    }

    pub(crate) fn memory_context_in(conn: &Connection, key: &SessionRef) -> Option<MemoryContext> {
        let text: Option<String> = conn
            .query_row(
                "SELECT context FROM memory_contexts WHERE runner = ?1 AND harness = ?2 AND session = ?3",
                params![key.runner, key.harness, key.session],
                |row| row.get(0),
            )
            .optional()
            .unwrap_or_else(|error| {
                tracing::warn!(
                    session = %key.session,
                    %error,
                    "ck-mc: session: loading its memory context failed"
                );
                None
            });
        text.and_then(|text| serde_json::from_str(&text).ok())
    }

    /// Store the first memory context. If one is already stored, keep and
    /// return it. Only a successful retry may replace a provisional choice.
    pub fn keep_memory_context(&self, key: &SessionRef, context: MemoryContext) -> MemoryContext {
        let text = serde_json::to_string(&context).expect("memory context serializes");
        let result = self.lock().execute(
            "INSERT INTO memory_contexts (runner, harness, session, context) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (runner, harness, session) DO NOTHING",
            params![key.runner, key.harness, key.session, text],
        );
        if let Err(error) = result {
            Self::log_memory_context_write_failure(key, error);
            return context;
        }
        self.memory_context(key).unwrap_or(context)
    }

    fn log_memory_context_write_failure(key: &SessionRef, error: rusqlite::Error) {
        tracing::warn!(
            session = %key.session,
            %error,
            "ck-mc: session: saving its memory context failed"
        );
    }

    /// Write a changed folder outcome at the end of the row order, so cold
    /// project reads see it instead of an older chat's outcome. A repeat
    /// with the same bytes does not update the row or run its triggers.
    pub(crate) fn write_project_context(&self, key: &SessionRef, context: &MemoryContext) -> bool {
        if self.fence(key).is_err() {
            return false;
        }
        let text = serde_json::to_string(context).expect("memory context serializes");
        let result = self.lock().execute(
            "INSERT INTO memory_contexts(runner, harness, session, context)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(runner, harness, session) DO UPDATE
                 SET context = excluded.context,
                     rowid = (SELECT max(rowid) + 1 FROM memory_contexts)
               WHERE memory_contexts.context IS NOT excluded.context",
            params![key.runner, key.harness, key.session, text],
        );
        match result {
            Ok(_) => true,
            Err(error) => {
                Self::log_memory_context_write_failure(key, error);
                false
            }
        }
    }

    /// Of the sessions `keys`, the one whose memory context was resolved
    /// last, among those that have one stored. A session's first context is
    /// inserted; replacing a changed outcome also puts it last
    /// ([`Self::write_project_context`]). A workspace
    /// change keeps the rowid ([`Self::set_memory_workspace`]) and resolves
    /// nothing again. SQLite gives each new row a rowid one above the largest
    /// there. VACUUM may renumber the rowids of a table
    /// without an INTEGER PRIMARY KEY (SQLite keeps their order then, though
    /// it doesn't promise to); nothing in this module vacuums this store.
    /// A runner rekey moves the row to the session's new key and keeps its
    /// rowid. An offline move-in does not carry the stored context to the
    /// destination's key: the moved session resolves its context again at
    /// its next Setup, and that newer row is then the most recent, which is
    /// the right answer, as it is the latest resolution. `None` when none of
    /// them has a context stored.
    pub fn latest_memory_context(&self, keys: &[SessionRef]) -> Option<SessionRef> {
        Self::latest_memory_context_in(&self.lock(), keys)
    }

    pub(crate) fn latest_memory_context_in<'a>(
        conn: &Connection,
        keys: impl IntoIterator<Item = &'a SessionRef>,
    ) -> Option<SessionRef> {
        let mut latest: Option<(i64, &SessionRef)> = None;
        for key in keys {
            let rowid: Option<i64> = conn
                .query_row(
                    "SELECT rowid FROM memory_contexts WHERE runner = ?1 AND harness = ?2 AND session = ?3",
                    params![key.runner, key.harness, key.session],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        session = %key.session,
                        %error,
                        "ck-mc: session: loading its memory context failed"
                    );
                    None
                });
            if let Some(rowid) = rowid.filter(|rowid| latest.is_none_or(|(at, _)| *rowid > at)) {
                latest = Some((rowid, key));
            }
        }
        latest.map(|(_, key)| key.clone())
    }

    /// Record the workspace a session's project is in now. It is the one
    /// part of a stored memory context that follows Entorhinal
    /// ([`crate::session::Session::follow_workspace`]).
    pub fn set_memory_workspace(&self, key: &SessionRef, workspace: Option<&str>) -> bool {
        let result = self.lock().execute(
            "UPDATE memory_contexts SET context = json_set(context, '$.workspace_id', ?4)
              WHERE runner = ?1 AND harness = ?2 AND session = ?3",
            params![key.runner, key.harness, key.session, workspace],
        );
        match result {
            Ok(changed) => changed != 0,
            Err(error) => {
                tracing::warn!(
                    session = %key.session,
                    %error,
                    "ck-mc: session: saving its new workspace failed"
                );
                false
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The store connection's `secure_delete` setting, for tests that check
    /// a clear restores it.
    #[cfg(test)]
    pub(crate) fn secure_delete_setting(&self) -> i64 {
        self.lock()
            .pragma_query_value(None, "secure_delete", |row| row.get(0))
            .unwrap()
    }

    #[cfg(test)]
    pub(crate) fn count_memory_context_writes(&self, count: Arc<std::sync::atomic::AtomicUsize>) {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};
        use std::sync::atomic::Ordering;

        self.lock()
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |event: TraceEvent<'_>| {
                    if let TraceEvent::Stmt(stmt, _) = event {
                        if [
                            "INSERT INTO memory_contexts",
                            "UPDATE memory_contexts",
                            "DELETE FROM memory_contexts",
                        ]
                        .iter()
                        .any(|&prefix| stmt.sql().starts_with(prefix))
                        {
                            count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }),
            )
            .unwrap();
    }

    /// The tables each transaction of this store writes and commits from now
    /// on, in order.
    #[cfg(test)]
    pub(crate) fn watch_transactions(&self) -> Arc<Mutex<Vec<BTreeSet<String>>>> {
        let committed = Arc::new(Mutex::new(Vec::new()));
        let open = Arc::new(Mutex::new(BTreeSet::new()));
        let mut connection = self.lock();
        let tables = Arc::clone(&open);
        connection
            .update_hook(Some(
                move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                    tables.lock().unwrap().insert(table.to_owned());
                },
            ))
            .unwrap();
        let ended = Arc::clone(&committed);
        connection
            .commit_hook(Some(move || {
                let tables = std::mem::take(&mut *open.lock().unwrap());
                ended.lock().unwrap().push(tables);
                false
            }))
            .unwrap();
        committed
    }

    #[cfg(test)]
    pub(crate) fn rehearsal_total_changes(&self) -> u64 {
        self.lock().total_changes()
    }

    #[cfg(test)]
    pub(crate) fn trace_rehearsal(
        &self,
        trace: impl FnMut(rusqlite::trace::TraceEvent<'_>) + Send + 'static,
    ) -> rusqlite::Result<()> {
        use rusqlite::trace::TraceEventCodes as Events;
        self.lock().trace_v2(
            Events::SQLITE_TRACE_STMT | Events::SQLITE_TRACE_PROFILE,
            Some(trace),
        )
    }

    /// Run a person's command whose subject is not a session at most once per
    /// subject and request id. The store's write lock is taken before `act`
    /// runs and held until its answer is stored, so a repeat of the same
    /// request never runs alongside the first: it finds the stored answer, or
    /// finds the store busy and is told nothing ran. `act` returns `Err` when
    /// the command refused before changing anything; nothing is stored then.
    /// Answers older than [`OWNER_ANSWER_RETENTION_MS`] are dropped here.
    pub(crate) fn owner_command<E>(
        &self,
        request: &OwnerRequest<'_>,
        now: i64,
        act: impl FnOnce() -> Result<cortexkit_role_user_commands::RunReply, E>,
    ) -> OwnerAnswer<E> {
        let connection = self.lock();
        Self::owner_command_in(&connection, request, now, act)
    }

    fn owner_command_in<E>(
        connection: &Connection,
        request: &OwnerRequest<'_>,
        now: i64,
        act: impl FnOnce() -> Result<cortexkit_role_user_commands::RunReply, E>,
    ) -> OwnerAnswer<E> {
        if connection.execute_batch("BEGIN IMMEDIATE").is_err() {
            return OwnerAnswer::NotRun(None);
        }
        let found = connection
            .execute(
                "DELETE FROM owner_command_answers WHERE stored_at < ?1",
                params![now.saturating_sub(OWNER_ANSWER_RETENTION_MS)],
            )
            .and_then(|_| {
                connection
                    .query_row(
                        "SELECT request_digest, answer FROM owner_command_answers
                          WHERE subject = ?1 AND request_id = ?2",
                        params![request.subject, request.request_id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()
            });
        let found = match found {
            Ok(found) => found,
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK");
                tracing::warn!(%error, "ck-mc: reading a stored command answer failed");
                return OwnerAnswer::NotRun(None);
            }
        };
        if let Some((digest, answer)) = found {
            let _ = connection.execute_batch("COMMIT");
            if digest != request.digest {
                return OwnerAnswer::Replayed(cortexkit_role_user_commands::RunReply::new(
                    "request_conflict",
                ));
            }
            return match serde_json::from_str(&answer) {
                Ok(reply) => OwnerAnswer::Replayed(reply),
                Err(_) => OwnerAnswer::NotRun(None),
            };
        }
        let reply = match act() {
            Ok(reply) => reply,
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK");
                return OwnerAnswer::NotRun(Some(error));
            }
        };
        let saved = connection
            .execute(
                "INSERT INTO owner_command_answers
                    (subject, request_id, request_digest, answer, stored_at, principal, caller)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    request.subject,
                    request.request_id,
                    request.digest,
                    serde_json::to_string(&reply).unwrap_or_default(),
                    now,
                    request.principal,
                    serde_json::to_string(request.caller).unwrap_or_default(),
                ],
            )
            .and_then(|_| connection.execute_batch("COMMIT"));
        match saved {
            Ok(()) => OwnerAnswer::Ran(reply),
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK");
                tracing::warn!(%error, "ck-mc: a command ran but its answer was not stored");
                OwnerAnswer::RanUnrecorded(reply)
            }
        }
    }

    /// End the committed prompt marker in its own transaction before applying
    /// the answer. Keep the connection through both short writes so a different
    /// command with the same id cannot run in between. This never waits on the prompt.
    pub(crate) fn finish_owner_prompt<E>(
        &self,
        request: &OwnerRequest<'_>,
        marker: &cortexkit_role_user_commands::RunReply,
        now: i64,
        after_marker: impl FnOnce(),
        act: impl FnOnce() -> Result<cortexkit_role_user_commands::RunReply, E>,
    ) -> OwnerAnswer<E> {
        let connection = self.lock();
        let Ok(answer) = serde_json::to_string(marker) else {
            return OwnerAnswer::NotRun(None);
        };
        if !matches!(
            connection.execute(
                "DELETE FROM owner_command_answers
              WHERE subject = ?1 AND request_id = ?2 AND request_digest = ?3 AND answer = ?4",
                params![request.subject, request.request_id, request.digest, answer],
            ),
            Ok(1)
        ) {
            return OwnerAnswer::NotRun(None);
        }
        after_marker();
        Self::owner_command_in(&connection, request, now, act)
    }

    #[cfg(test)]
    fn record_write(&self, started: std::time::Instant) {
        self.write_max_ns.fetch_max(
            started.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    #[cfg(test)]
    pub(crate) fn take_write_max_ns(&self) -> u64 {
        self.write_max_ns
            .swap(0, std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn take_app_writes(&self) -> (u64, u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.index_writes.swap(0, Relaxed),
            self.snapshot_writes.swap(0, Relaxed),
            self.decision_inserts.swap(0, Relaxed) + self.decision_updates.swap(0, Relaxed),
        )
    }

    /// The view decision rows written since the last call: rows inserted
    /// for offered views, and rows updated for a changed status.
    #[cfg(test)]
    pub(crate) fn take_decision_writes(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.decision_inserts.swap(0, Relaxed),
            self.decision_updates.swap(0, Relaxed),
        )
    }

    #[cfg(test)]
    pub(crate) fn with_connection_held(&self, f: impl FnOnce()) {
        let _connection = self.lock();
        f();
    }
}

#[cfg(test)]
#[path = "store_commit_probe.rs"]
mod commit_probe;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_flush_readback_for_sessions_openers() {
        use crate::sqlite_checkpoint::assert_readback;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        assert_readback(&store.lock(), "foreground sessions writer");
        drop(store);
        let store = Store::open_for_move(&path).unwrap();
        assert_readback(&store.lock(), "offline sessions mover");
        drop(store);
        let rollback = open_sessions_file(&path).unwrap();
        assert_readback(&rollback, "offline removal of retire metadata");
    }

    #[test]
    fn bundled_sqlite_has_wal_reset_fix() {
        let conn = Connection::open_in_memory().expect("open temporary SQLite database");
        let version: String = conn
            .query_row("SELECT sqlite_version()", [], |row| row.get(0))
            .expect("read bundled SQLite version");
        println!("Bundled SQLite: {version}");
        let parts: Vec<u32> = version
            .split('.')
            .map(|part| part.parse().expect("numeric SQLite version component"))
            .collect();
        assert!(
            parts.as_slice() >= &[3, 51, 3],
            "SQLite {version} predates the WAL-reset fix required by this build (3.51.3)"
        );
    }

    #[test]
    #[ignore = "explicit offline backup only; never opens a live store"]
    fn offline_copy_version_three_migration_preserves_every_session() {
        use sha2::{Digest, Sha256};
        let path = PathBuf::from(
            std::env::var_os("NOTICE_COST_MIGRATION_COPY").expect("supply an offline backup copy"),
        );
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            3
        );
        let rows = {
            let mut stmt = conn.prepare("SELECT runner,harness,session,state FROM sessions ORDER BY runner,harness,session").unwrap();
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        SessionRef::new(
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ),
                        r.get::<_, String>(3)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            rows
        };
        let before: Vec<(SessionRef, Durable)> = rows
            .into_iter()
            .map(|(key, text)| {
                (
                    key,
                    serde_json::from_str(&text).expect("version-three Durable"),
                )
            })
            .collect();
        drop(conn);
        let store = Store::open(&path).unwrap();
        for (index, (key, expected)) in before.iter().enumerate() {
            assert!(
                store.load(key).as_ref() == Some(expected),
                "decoded state differs for offline-copy row {index}"
            );
            println!("offline-copy row {index}: harness={} session_sha256={:x} decoded equality PASS baseline={} pending_views={}",key.harness,Sha256::digest(key.session.as_bytes()),expected.baseline.is_some(),expected.unconfirmed.len());
        }
        println!(
            "Offline copy migrated 3 -> 5: {}/{} sessions decoded identically",
            before.len(),
            before.len()
        );
    }

    /// Rehearses the version-four app snapshot split on a copy of a real
    /// store: every saved snapshot must load back from the new rows exactly as
    /// it was stored whole, apart from its summaries, which the replica now
    /// reads from `mc.db`. Decisions are left out of the comparison: app
    /// reads take them from their own rows (`view_decisions`), which may be
    /// newer than the copy inside the old snapshot.
    #[test]
    #[ignore = "explicit offline backup only; never opens a live store"]
    fn offline_copy_version_four_migration_preserves_every_app_snapshot() {
        use serde_json::{json, Value};
        let path = PathBuf::from(
            std::env::var_os("APP_SNAPSHOT_MIGRATION_COPY").expect("supply an offline backup copy"),
        );
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            4
        );
        let fields = [
            "key",
            "base",
            "newest",
            "ready",
            "meta",
            "breakdown",
            "messages",
        ];
        let mut before: Vec<Value> = {
            let mut stmt = conn
                .prepare("SELECT snapshot FROM app_read_snapshots")
                .unwrap();
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .map(|text| {
                    let whole: Value =
                        serde_json::from_str(&text.unwrap()).expect("version-four snapshot");
                    fields
                        .iter()
                        .map(|field| (field.to_string(), whole[field].clone()))
                        .collect::<serde_json::Map<_, _>>()
                        .into()
                })
                .collect();
            rows
        };
        drop(conn);
        let store = Store::open(&path).unwrap();
        let mut after: Vec<Value> = crate::app_read::persistence::load(&store.lock())
            .unwrap()
            .iter()
            .map(|snapshot| {
                let s = snapshot.rendered();
                json!({"key":s.key, "base":s.base, "newest":s.newest, "ready":s.ready, "meta":s.meta, "breakdown":s.breakdown,
                    "messages":s.messages.iter().map(|(mid, m)| (mid.clone(), json!({"ordinal":m.ordinal, "at_ms":m.at_ms, "row":m.row}))).collect::<serde_json::Map<_, _>>()})
            })
            .collect();
        let order = |s: &Value| s["key"].to_string();
        before.sort_by_key(order);
        after.sort_by_key(order);
        assert_eq!(after.len(), before.len(), "session count changed");
        for (expected, loaded) in before.iter().zip(&after) {
            assert!(
                loaded == expected,
                "snapshot differs for {}/{}",
                expected["key"]["harness"],
                expected["key"]["session"]
            );
        }
        println!(
            "Offline copy migrated 4 -> {SCHEMA_VERSION}: {}/{} app snapshots load identically",
            before.len(),
            before.len()
        );
    }

    #[test]
    fn a_new_store_records_the_supported_schema_version() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.db");
        drop(Store::open(&path).unwrap());
        let connection = Connection::open(path).unwrap();
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 9);
        let answers: u32 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'owner_command_answers'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            answers, 1,
            "version 6 keeps the person's owner-command answers"
        );
        let tables: u32 = connection.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('app_read_headers','app_read_messages','app_read_message_index','view_decisions')", [], |row| row.get(0)).unwrap();
        assert_eq!(tables, 4);
        let lists: u32 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'app_read_decisions'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(lists, 0, "version 7 keeps no per-session decision lists");
        let summaries: u32 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'app_read_summaries'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(summaries, 0, "version 8 keeps no summary rows");
    }

    #[test]
    fn a_newer_store_is_refused_without_changing_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.db");
        let connection = Connection::open(&path).unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(connection);
        let before = std::fs::read(&path).unwrap();
        let error = Store::open(&path)
            .err()
            .expect("newer stores must be refused");
        assert!(error.contains("store_too_new"), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!path.with_file_name("sessions.db-wal").exists());
    }

    #[test]
    fn an_unversioned_session_store_is_adopted_without_losing_rows() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.db");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TABLE sessions (runner TEXT, harness TEXT, session TEXT, state TEXT, PRIMARY KEY(runner, harness, session)); INSERT INTO sessions VALUES ('r', 'h', 's', '{}');").unwrap();
        drop(connection);
        drop(Store::open(&path).unwrap());
        let connection = Connection::open(path).unwrap();
        let count: u32 = connection
            .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }
    #[test]
    fn repeated_successful_save_does_not_write_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        let key = SessionRef::new("runner", "pi", "session");
        let state = Durable::default();
        store.save(&key, &state).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TRIGGER forbid_redundant_state_write BEFORE UPDATE ON sessions BEGIN SELECT RAISE(ABORT, 'redundant state write'); END;").unwrap();
        store.save(&key, &state).unwrap();
        assert_eq!(store.load(&key), Some(state));
    }

    /// A save writes a baseline's summary attribution by copying the JSON
    /// made with its list, not by serializing the items again; those bytes
    /// are what a full serialization of the state writes, after the items
    /// change and after the state is loaded back.
    #[test]
    fn a_save_copies_the_summary_items_json_that_a_full_serialization_writes() {
        use crate::summary::head::{SummaryItem, SummaryItems};
        let dir = tempfile::tempdir().unwrap();
        let key = SessionRef::new("runner", "pi", "session");
        let saved = |path: &Path| -> String {
            Connection::open(path)
                .unwrap()
                .query_row("SELECT state FROM sessions", [], |row| row.get(0))
                .unwrap()
        };
        let items = |count: u64| -> Vec<SummaryItem> {
            (1..=count)
                .map(|id| SummaryItem {
                    compartment_id: id.to_string(),
                    tier: (id % 4 + 1) as u8,
                    tokens: id * 17,
                })
                .collect()
        };
        let with_items = |summary_items: SummaryItems| Durable {
            baseline: Some(Arc::new(Baseline {
                summary_items,
                through_sequence: 5,
                m0: "<session-history>\nshort\n</session-history>".into(),
                ..Default::default()
            })),
            version: 3,
            ..Default::default()
        };

        // The save copies the list's JSON as it was made.
        let path = dir.path().join("copied.db");
        Store::open(&path)
            .unwrap()
            .save(
                &key,
                &with_items(SummaryItems::with_json(items(2), "[\"copied\"]")),
            )
            .unwrap();
        assert!(saved(&path).contains(r#""summary_items":["copied"]"#));

        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        let mut state = with_items(SummaryItems::new(items(3)));
        store.save(&key, &state).unwrap();
        assert_eq!(saved(&path), serde_json::to_string(&state).unwrap());
        Arc::make_mut(state.baseline.as_mut().unwrap()).summary_items = SummaryItems::new(items(5));
        store.save(&key, &state).unwrap();
        let written = saved(&path);
        assert_eq!(written, serde_json::to_string(&state).unwrap());

        let loaded = store.load(&key).unwrap();
        assert_eq!(loaded, state);
        let again = dir.path().join("again.db");
        Store::open(&again).unwrap().save(&key, &loaded).unwrap();
        assert_eq!(saved(&again), written);
    }
    #[test]
    fn version_three_migration_preserves_baselines_pending_views_and_rollback_state() {
        use cortexkit_role_compaction::read::Role;
        use cortexkit_role_compaction::view::{Edit, EditOp, InsertAt, InsertedMessage, View};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let legacy = Store::create_version_three_for_tests(&path).unwrap();
        let old = Baseline {
            m0: "old immutable history ".repeat(1_000).into(),
            ..Baseline::default()
        };
        let base = Baseline {
            m0: "current immutable history ".repeat(1_000).into(),
            ..Baseline::default()
        };
        let view = |version, text: &str| {
            View::seal(
                version,
                vec![Edit::new(
                    version,
                    EditOp::Insert {
                        at: InsertAt::Start,
                        message: InsertedMessage::new("history", Role::User, vec![text.to_owned()]),
                    },
                )],
            )
        };
        let pending = serde_json::from_value(serde_json::json!({
            "view":view(2,&base.m0),"covered":[],"before":{
                "latest":view(1,&old.m0),"queued":[],"refused_once":[],"emergency_latched":false,
                "baseline":old,"fold_due":false,"caveman":{"depths":[],"english_word_rules":null},"cut":19,"pruned_turns":3
            }
        })).unwrap();
        let state = Durable {
            version: 2,
            baseline: Some(Arc::new(base)),
            unconfirmed: vec![pending],
            ..Durable::default()
        };
        let keys = [
            SessionRef::new("runner", "pi", "one"),
            SessionRef::new("runner", "opencode2", "two"),
        ];
        for key in &keys {
            legacy.save(key, &state).unwrap();
            assert_eq!(legacy.load(key), Some(state.clone()));
        }
        drop(legacy);
        let migrated = Store::open(&path).unwrap();
        assert_eq!(
            migrated
                .lock()
                .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        for key in &keys {
            assert_eq!(migrated.load(key), Some(state.clone()));
        }
        let blobs: usize = migrated
            .lock()
            .query_row("SELECT COUNT(*) FROM state_texts", [], |r| {
                read_unsigned(r, 0)
            })
            .unwrap();
        assert_eq!(
            blobs, 2,
            "current and rollback history each stored once across sessions"
        );
        assert!(Store::create_version_three_for_tests(&path)
            .err()
            .unwrap()
            .starts_with("store_too_new:"));
    }

    #[test]
    fn failed_normalized_save_does_not_cache_uncommitted_text_references() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Store::open(&path).unwrap();
        let key = SessionRef::new("runner", "pi", "retry");
        let state = Durable {
            baseline: Some(Arc::new(Baseline {
                m0: "immutable history ".repeat(1_000).into(),
                ..Baseline::default()
            })),
            ..Durable::default()
        };
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TRIGGER fail_state_insert BEFORE INSERT ON sessions BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(store.save(&key, &state).is_err());
        conn.execute_batch("DROP TRIGGER fail_state_insert;")
            .unwrap();
        store.save(&key, &state).unwrap();
        assert_eq!(store.load(&key), Some(state));
    }

    #[test]
    fn retired_history_text_is_collected_only_after_its_last_session_reference() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        let one = SessionRef::new("runner", "pi", "one");
        let two = SessionRef::new("runner", "pi", "two");
        let original = Durable {
            baseline: Some(Arc::new(Baseline {
                m0: "old history ".repeat(1_000).into(),
                ..Baseline::default()
            })),
            ..Durable::default()
        };
        let newer = Durable {
            baseline: Some(Arc::new(Baseline {
                m0: "new history ".repeat(1_000).into(),
                ..Baseline::default()
            })),
            ..Durable::default()
        };
        store.save(&one, &original).unwrap();
        store.save(&two, &original).unwrap();
        store.save(&one, &newer).unwrap();
        assert_eq!(store.load(&two), Some(original));
        assert_eq!(
            store
                .lock()
                .query_row("SELECT COUNT(*) FROM state_texts", [], |r| read_unsigned::<
                    usize,
                >(
                    r, 0
                ))
                .unwrap(),
            2
        );
        store.save(&two, &newer).unwrap();
        assert_eq!(
            store
                .lock()
                .query_row("SELECT COUNT(*) FROM state_texts", [], |r| read_unsigned::<
                    usize,
                >(
                    r, 0
                ))
                .unwrap(),
            1
        );
        assert_eq!(store.load(&one), Some(newer.clone()));
        assert_eq!(store.load(&two), Some(newer));
    }
}

#[cfg(test)]
#[path = "store_view_decisions_tests.rs"]
mod view_decisions_tests;

#[cfg(test)]
#[path = "store_save_tests.rs"]
mod save_tests;

#[cfg(test)]
#[path = "store_marked_tests.rs"]
mod marked_tests;

/// The timed message `near` asks for among the times a session saved for the
/// messages its transcript index let go (`app_read_message_index` in
/// `sessions.db`), as its number and time, in one indexed query.
pub(crate) fn saved_time_near(
    conn: &Connection,
    (runner, harness, session): (&str, &str, &str),
    near: mc_db::summary_dates::Near,
) -> Option<(i64, u64)> {
    let sql = if near.newest {
        "SELECT ordinal, at_ms FROM app_read_message_index
          WHERE runner = ?1 AND harness = ?2 AND session = ?3
            AND ordinal BETWEEN ?4 AND ?5 AND at_ms > 0
          ORDER BY ordinal DESC LIMIT 1"
    } else {
        "SELECT ordinal, at_ms FROM app_read_message_index
          WHERE runner = ?1 AND harness = ?2 AND session = ?3
            AND ordinal BETWEEN ?4 AND ?5 AND at_ms > 0
          ORDER BY ordinal ASC LIMIT 1"
    };
    conn.prepare_cached(sql)
        .and_then(|mut statement| {
            statement
                .query_row(
                    params![runner, harness, session, near.low, near.high],
                    |row| Ok((row.get(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
        })
        .ok()
        .flatten()
        .and_then(|(number, at)| Some((number, u64::try_from(at).ok()?)))
}

#[cfg(test)]
#[path = "store/saved_times_tests.rs"]
mod saved_times_tests;

/// Remove the retire feature's mark (`agent_gone`) from every stored memory
/// context in the `sessions.db` at `path`, as part of rolling `mc.db`
/// back from schema 114: a later 114 build then reads each context as
/// resolved afresh. Returns how many contexts changed; a missing file
/// changes nothing. Every program using the store must be stopped.
pub fn rollback_agent_gone(path: &std::path::Path) -> Result<usize, String> {
    if !path.is_file() {
        return Ok(0);
    }
    let conn = open_sessions_file(path).map_err(|error| error.to_string())?;
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'memory_contexts')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_table {
        return Ok(0);
    }
    conn.execute(
        "UPDATE memory_contexts SET context = json_remove(context, '$.agent_gone')
          WHERE json_valid(context) AND json_type(context, '$.agent_gone') IS NOT NULL",
        [],
    )
    .map_err(|error| error.to_string())
}
