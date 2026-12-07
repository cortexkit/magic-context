//! A rehearsal of a retire on copies of a real store pair, run by hand
//! before a build is placed. Fresh test stores hold only the tables this
//! build creates; a real store also holds what earlier versions left, so
//! this is where a retire meets those. It is `#[ignore]`d and reads its
//! inputs from the environment:
//!
//! - `MC_RETIRE_CONTEXT_COPY`, `MC_RETIRE_SESSIONS_COPY`: canonical
//!   absolute paths of the two copies, under this checkout's
//!   `target/scratch/`. Any other place, a symbolic or hard link to a
//!   database or one of its sidecar files, and anything inside
//!   `~/.local/share/cortexkit` or `~/.config/cortexkit` is refused.
//! - `MC_RETIRE_CHATS='<entry>,…'`: the stand-in list's entries, each one
//!   of `<harness>:<session id>` (opened here), `unopened:<ref kind>:<ref>`
//!   (moved here and never opened; its chat is found through the move
//!   journal copy's activated imports), or
//!   `held:<other agent>/<other harness>:<harness>:<session id>` (opened,
//!   with another agent holding the id under another harness); or
//!   `MC_RETIRE_PICK=<n>` to let the rehearsal pick `n` chats, each listed
//!   opened under the harness it was found under.
//!
//! No daemon, Entorhinal or Engram is reached. Entorhinal's list is a
//! stand-in that names the chosen chats the way its samples do (complete,
//! caught up, nobody else holding them), read twice a minute apart on the
//! paused test clock. The delete is the real round's, to the end: the
//! fence, the secure delete, the evidence scrub, and the Engram discards,
//! which are recorded and never sent. A move journal is read only from a
//! copy beside the context copy (`agent-data/journal.json`), when one is
//! there.
//!
//! Nothing it prints holds message text, memory text or quotes: text
//! fragments are compared in memory and reported as counts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::agent_data::journal::{Imports, Journal};
use crate::retire::listing::{Listing, RetiredChat};
use crate::retire::tables::{Scope, DELETED};
use crate::retire::tests::support_tests::Listed;
use crate::retire::{rows, Host, Retire, REPEAT_AFTER};
use crate::store::Store;

/// The sidecar files SQLite may keep beside a database.
const SIDECARS: &[&str] = &["-wal", "-shm", "-journal"];

/// Where the copies must be: `target/scratch/` of this checkout.
fn scratch_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/scratch")
}

/// The folders of a person's live stores, which a rehearsal never opens.
fn live_folders(home: &Path) -> Vec<PathBuf> {
    let mut folders = vec![
        home.join(".local/share/cortexkit"),
        home.join(".config/cortexkit"),
    ];
    for (name, under) in [
        ("XDG_DATA_HOME", "cortexkit"),
        ("XDG_CONFIG_HOME", "cortexkit"),
    ] {
        if let Some(base) = std::env::var_os(name) {
            folders.push(PathBuf::from(base).join(under));
        }
    }
    folders
        .into_iter()
        .map(|folder| folder.canonicalize().unwrap_or(folder))
        .collect()
}

/// Refuse a file that is a symbolic link or has more than one name.
fn plain_file(path: &Path, what: &str) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("{what} {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing {what} {}: it is a symbolic link",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "refusing {what} {}: it is not a regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(format!(
                "refusing {what} {}: it has {} names (a hard link)",
                path.display(),
                meta.nlink()
            ));
        }
    }
    Ok(())
}

/// The copy at `given`, once it passes every guard: an absolute path that
/// is already canonical (no link or `..` on the way), under `scratch`, not
/// inside a live folder of `home`, and a plain file whose sidecars are
/// plain files too.
pub(super) fn guarded_copy(given: &str, scratch: &Path, home: &Path) -> Result<PathBuf, String> {
    let path = PathBuf::from(given);
    if !path.is_absolute() {
        return Err(format!("refusing {given}: not an absolute path"));
    }
    plain_file(&path, "the store copy")?;
    let real = path
        .canonicalize()
        .map_err(|error| format!("{given}: {error}"))?;
    if real != path {
        return Err(format!(
            "refusing {given}: not its canonical path ({})",
            real.display()
        ));
    }
    for live in live_folders(home) {
        if real.starts_with(&live) {
            return Err(format!(
                "refusing {given}: it is inside the live folder {}",
                live.display()
            ));
        }
    }
    let scratch = scratch
        .canonicalize()
        .map_err(|error| format!("{}: {error}", scratch.display()))?;
    if !real.starts_with(&scratch) || real == scratch {
        return Err(format!("refusing {given}: not under {}", scratch.display()));
    }
    for sidecar in SIDECARS {
        let side = sidecar_of(&real, sidecar);
        if std::fs::symlink_metadata(&side).is_ok() {
            plain_file(&side, "the sidecar")?;
        }
    }
    Ok(real)
}

fn sidecar_of(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// A database and its sidecars that exist.
fn files_of(path: &Path) -> Vec<PathBuf> {
    std::iter::once(path.to_owned())
        .chain(SIDECARS.iter().map(|suffix| sidecar_of(path, suffix)))
        .filter(|file| file.exists())
        .collect()
}

/// The bytes of a database and its sidecars.
fn size_of(path: &Path) -> u64 {
    files_of(path)
        .iter()
        .filter_map(|file| std::fs::metadata(file).ok())
        .map(|meta| meta.len())
        .sum()
}

/// `MC_RETIRE_CHATS`: `<harness>:<session id>` pairs, comma separated. A
/// session id may itself hold `:`; the harness never does.
pub(super) fn parse_chats(text: &str) -> Result<Vec<(String, String)>, String> {
    let chats: Vec<(String, String)> = text
        .split(',')
        .map(str::trim)
        .filter(|one| !one.is_empty())
        .map(|one| {
            let (harness, session) = one
                .split_once(':')
                .ok_or_else(|| format!("`{one}` is not <harness>:<session id>"))?;
            if harness.trim().is_empty() || session.trim().is_empty() {
                return Err(format!("`{one}` is not <harness>:<session id>"));
            }
            Ok((harness.trim().to_owned(), session.trim().to_owned()))
        })
        .collect::<Result<_, String>>()?;
    if chats.is_empty() {
        return Err("MC_RETIRE_CHATS names no chat".into());
    }
    Ok(chats)
}

/// One entry of the stand-in list, as `MC_RETIRE_CHATS` writes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Spec {
    Opened {
        harness: String,
        session: String,
        /// Another agent holding the id, and its harness.
        held_by: Option<(String, String)>,
    },
    Unopened {
        ref_kind: String,
        reference: String,
    },
}

/// `MC_RETIRE_CHATS` as entries: see the module comment.
pub(super) fn parse_entries(text: &str) -> Result<Vec<Spec>, String> {
    let mut specs = Vec::new();
    for one in text.split(',').map(str::trim).filter(|one| !one.is_empty()) {
        let wrong = || format!("`{one}` is not an entry; see the rehearsal's module comment");
        if let Some(rest) = one.strip_prefix("unopened:") {
            let (ref_kind, reference) = rest.split_once(':').ok_or_else(wrong)?;
            if ref_kind.trim().is_empty() || reference.trim().is_empty() {
                return Err(wrong());
            }
            specs.push(Spec::Unopened {
                ref_kind: ref_kind.into(),
                reference: reference.into(),
            });
            continue;
        }
        let (held_by, rest) = match one.strip_prefix("held:") {
            Some(rest) => {
                let (other, rest) = rest.split_once(':').ok_or_else(wrong)?;
                let (agent, harness) = other.split_once('/').ok_or_else(wrong)?;
                (Some((agent.to_owned(), harness.to_owned())), rest)
            }
            None => (None, one),
        };
        let (harness, session) = parse_chats(rest)?.pop().ok_or_else(wrong)?;
        specs.push(Spec::Opened {
            harness,
            session,
            held_by,
        });
    }
    if specs.is_empty() {
        return Err("MC_RETIRE_CHATS names no chat".into());
    }
    Ok(specs)
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// Context tables with an index on the chat id, asked whether they hold a
/// chat: enough to know a chat is stored here without reading whole tables.
const CHAT_PROBES: &[(&str, &str)] = &[
    ("message_fts_rowid_map", "session_id"),
    ("session_meta", "session_id"),
    ("tags", "session_id"),
    ("compartments", "session_id"),
    ("message_history_index", "session_id"),
    ("notes", "session_id"),
    ("memory_publications", "source_session_id"),
    ("session_agent", "session"),
];

/// The context tables that hold a chat, and its `(runner, harness)`
/// holders in `sessions.db`.
type StoredIn = (Vec<&'static str>, Vec<(String, String)>);

/// Where chat id `session` is stored: the context tables that hold it, and
/// its holders in `sessions.db`.
fn stored_in(conn: &Connection, store: &Store, session: &str) -> Result<StoredIn, String> {
    let mut tables = Vec::new();
    for (table, column) in CHAT_PROBES {
        if !table_exists(conn, table) {
            continue;
        }
        let held: bool = conn
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} = ?1)"),
                [session],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if held {
            tables.push(*table);
        }
    }
    Ok((tables, store.session_holders(session)?))
}

/// Refuse a chosen chat the stores hold nothing of.
pub(super) fn check_chosen(
    conn: &Connection,
    store: &Store,
    chats: &[(String, String)],
) -> Result<(), String> {
    for (harness, session) in chats {
        let (tables, holders) = stored_in(conn, store, session)?;
        if tables.is_empty() && holders.is_empty() {
            return Err(format!(
                "refusing: the chosen chat {harness}:{session} is not in either store"
            ));
        }
    }
    Ok(())
}

/// The move journal copy beside the context copy, when there is one, read
/// with the module's own reader.
fn journal_copy(context: &Path, scratch: &Path, home: &Path) -> Option<Journal> {
    let path = crate::agent_data::journal::path(context);
    if std::fs::symlink_metadata(&path).is_err() {
        return None;
    }
    let path = guarded_copy(&path.to_string_lossy(), scratch, home)
        .unwrap_or_else(|error| panic!("the move journal copy: {error}"));
    Some(Journal::load(path))
}

/// What the rehearsal measures on the context copy's connection, from its
/// statement trace: the longest write transaction and write-lock hold, and
/// the statements run while the retire's fence stood.
#[derive(Default)]
struct Meter {
    /// When the open transaction began, and whether it is the outer one a
    /// savepoint opened (by name).
    began: Option<(Instant, Option<String>)>,
    /// When the open transaction first took the write lock.
    wrote: Option<Instant>,
    longest_transaction: Duration,
    longest_hold: Duration,
    /// Counting the statements run under the fence.
    fenced: bool,
    fence_statements: u64,
    fence_writes: u64,
}

fn first_words(sql: &str) -> String {
    sql.split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

fn writes(sql: &str) -> bool {
    let word = first_words(sql);
    if word.starts_with("WITH") {
        let upper = sql.to_ascii_uppercase();
        return ["INSERT ", "UPDATE ", "DELETE ", "REPLACE "]
            .iter()
            .any(|verb| upper.contains(verb));
    }
    [
        "INSERT", "UPDATE", "DELETE", "REPLACE", "CREATE", "DROP", "ALTER",
    ]
    .iter()
    .any(|verb| word.starts_with(verb))
}

impl Meter {
    fn statement(&mut self, sql: &str) {
        // A trigger's or FTS5's own statements are part of the one that
        // fired them.
        if sql.starts_with("--") {
            return;
        }
        if sql.contains("CREATE TRIGGER IF NOT EXISTS retire_fence_") {
            self.fenced = true;
        }
        if self.fenced {
            self.fence_statements += 1;
            if writes(sql) {
                self.fence_writes += 1;
            }
        }
        let word = first_words(sql);
        let now = Instant::now();
        if word.starts_with("BEGIN IMMEDIATE") || word.starts_with("BEGIN EXCLUSIVE") {
            self.began = Some((now, None));
            self.wrote = Some(now);
        } else if word.starts_with("BEGIN") {
            self.began = Some((now, None));
            self.wrote = None;
        } else if word.starts_with("SAVEPOINT") && self.began.is_none() {
            let name = sql.split_whitespace().nth(1).map(str::to_owned);
            self.began = Some((now, name));
            self.wrote = None;
        } else if self.began.is_some() && self.wrote.is_none() && writes(sql) {
            self.wrote = Some(now);
        }
    }

    fn finished(&mut self, sql: &str, took: Duration) {
        if sql.starts_with("--") {
            return;
        }
        let word = first_words(sql);
        let now = Instant::now();
        let ends = match &self.began {
            None => false,
            Some((_, None)) => {
                word.starts_with("COMMIT")
                    || word.starts_with("END")
                    || (word.starts_with("ROLLBACK") && !word.starts_with("ROLLBACK TO"))
            }
            Some((_, Some(name))) => {
                word.starts_with("RELEASE") && sql.split_whitespace().last() == Some(name.as_str())
            }
        };
        if ends {
            let (began, _) = self.began.take().expect("an open transaction");
            self.longest_transaction = self.longest_transaction.max(now - began);
            if let Some(wrote) = self.wrote.take() {
                self.longest_hold = self.longest_hold.max(now - wrote);
            }
        } else if self.began.is_none() && writes(sql) {
            // A write outside a transaction holds the lock for its own run.
            self.longest_transaction = self.longest_transaction.max(took);
            self.longest_hold = self.longest_hold.max(took);
        }
    }
}

/// Trace `conn`'s statements into `meter`.
fn meter(conn: &mut Connection, meter: &Arc<Mutex<Meter>>) {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    let meter = Arc::clone(meter);
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT | TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(move |event: TraceEvent<'_>| match event {
            TraceEvent::Stmt(_, sql) => meter.lock().unwrap().statement(sql),
            TraceEvent::Profile(statement, took) => {
                meter.lock().unwrap().finished(&statement.sql(), took)
            }
            _ => {}
        }),
    )
    .unwrap();
}

/// The module's side for the rehearsal: the context copy's connection runs
/// the writer's jobs, the sessions copy is the real store, a move journal
/// copy (if any) says which chats a move holds, and Engram is never asked.
struct RehearsalHost {
    conn: Mutex<Connection>,
    store: Arc<Store>,
    journal: Option<Journal>,
    gate: crate::agent_data::gate::Gate,
    /// Every Engram discard the round asked for; none is sent.
    discards: Mutex<Vec<String>>,
    /// The longest `sessions.db` write: one transaction per clear.
    sessions_longest: Mutex<Duration>,
    sessions_writes: Mutex<u64>,
}

impl Host for Arc<RehearsalHost> {
    fn write(&self, job: crate::search::background::ContextJob) -> bool {
        let mut conn = self.conn.lock().unwrap();
        job(Some(&mut conn));
        true
    }

    fn frozen(&self, session: &str) -> bool {
        // As the module decides: a chat released to another computer is not
        // held here; any other move hold keeps it.
        self.journal.as_ref().is_some_and(|journal| {
            match journal.gate().check_moves_session(session) {
                Ok(()) => false,
                Err(gated) => gated.code != crate::agent_data::gate::SESSION_MOVED,
            }
        })
    }

    fn hold_deciding(&self, session: &str) -> bool {
        self.gate.try_hold_deciding(session)
    }

    fn hold(&self, session: &str, state: crate::agent_data::gate::Retired) {
        self.gate.hold_retired(session, state);
    }

    fn release(&self, session: &str) {
        self.gate.release_retired(session);
    }

    fn stop(&self, _session: &str) -> crate::retire::Stopped {
        // Nothing is loaded in a rehearsal.
        Box::pin(async {})
    }

    fn clear_sessions_db(&self, runner: &str, harness: &str, session: &str) -> Result<u64, String> {
        let started = Instant::now();
        let cleared = self.store.clear_session_overwriting(
            &cortexkit_role_compaction::read::SessionRef::new(runner, harness, session),
        );
        let took = started.elapsed();
        let mut longest = self.sessions_longest.lock().unwrap();
        *longest = (*longest).max(took);
        *self.sessions_writes.lock().unwrap() += 1;
        cleared
    }

    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String> {
        self.store.session_holders(session)
    }

    fn unknown_session_tables(&self) -> Result<Vec<String>, String> {
        self.store.unknown_tables()
    }

    fn reset_sessions_log(&self) -> Result<crate::retire::wal::Reset, String> {
        self.store.reset_log()
    }

    fn discard(&self, session_ref: String) -> crate::retire::Discarding {
        // Recorded, never sent: the discard stays pending.
        self.discards.lock().unwrap().push(session_ref);
        Box::pin(async {
            Err(crate::client::DoorRefusal::unavailable(
                "a rehearsal sends nothing to Engram",
            ))
        })
    }

    fn imports(&self) -> Imports {
        match &self.journal {
            Some(journal) => journal.activated_imports(),
            None => Imports::Read(Vec::new()),
        }
    }
}

/// The rows of the chosen chats, named by what keys them. Filled before the
/// delete, in `temp` tables of a connection that only counts, so they are
/// still known after the rows that led to them are gone.
fn mark_chosen(census: &Connection, chats: &BTreeSet<String>, chosen: &[Chosen]) {
    census
        .execute_batch(
            "PRAGMA temp_store = MEMORY;
             CREATE TEMP TABLE rc_sessions (s TEXT PRIMARY KEY);
             CREATE TEMP TABLE rc_pubs (p TEXT PRIMARY KEY);
             CREATE TEMP TABLE rc_facts (id INTEGER PRIMARY KEY);
             CREATE TEMP TABLE rc_blocks (id INTEGER PRIMARY KEY);
             CREATE TEMP TABLE rc_fts (id INTEGER PRIMARY KEY);
             CREATE TEMP TABLE rc_move_keys (key TEXT PRIMARY KEY);
             CREATE TEMP TABLE rc_meta_ranges (low TEXT, high TEXT, digits INTEGER);",
        )
        .unwrap();
    for chat in chats {
        census
            .execute("INSERT INTO temp.rc_sessions VALUES (?1)", [chat])
            .unwrap();
    }
    let fill = [
        ("memory_publications", "INSERT OR IGNORE INTO temp.rc_pubs SELECT publication_id FROM memory_publications WHERE source_session_id IN (SELECT s FROM temp.rc_sessions)"),
        ("memory_pending_facts", "INSERT OR IGNORE INTO temp.rc_facts SELECT id FROM memory_pending_facts WHERE publication_id IN (SELECT p FROM temp.rc_pubs)"),
        ("memory_fact_blocks", "INSERT OR IGNORE INTO temp.rc_blocks SELECT id FROM memory_fact_blocks WHERE publication_id IN (SELECT p FROM temp.rc_pubs)"),
        ("message_fts_rowid_map", "INSERT OR IGNORE INTO temp.rc_fts SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id IN (SELECT s FROM temp.rc_sessions)"),
    ];
    for (table, sql) in fill {
        if table_exists(census, table) {
            census.execute(sql, []).unwrap();
        }
    }
    if table_exists(census, "schema_migrations_meta") {
        let records = super::move_records::MoveRecords::read(census).unwrap();
        for chat in chats {
            for key in records.keys(chat) {
                census
                    .execute("INSERT OR IGNORE INTO temp.rc_move_keys VALUES (?1)", [key])
                    .unwrap();
            }
            let harnesses = chosen
                .iter()
                .filter(|one| &one.session == chat)
                .map(|one| one.harness.clone())
                .collect();
            let staging = super::move_records::staging_records(census, chat, &harnesses).unwrap();
            let possible_progress = super::move_records::progress_candidates(chat, &harnesses);
            for key in super::metadata::session_keys(chat)
                .chain(staging.iter().map(|(key, _)| key.clone()))
            {
                census
                    .execute("INSERT OR IGNORE INTO temp.rc_move_keys VALUES (?1)", [key])
                    .unwrap();
            }
            for harness in harnesses {
                let key = crate::move_in::fence_key(&harness, chat);
                if records.unowned_legacy_at(&key) {
                    census
                        .execute("INSERT OR IGNORE INTO temp.rc_move_keys VALUES (?1)", [key])
                        .unwrap();
                }
            }
            let ranges = [
                super::metadata::index_skip_range(chat),
                super::metadata::tag_owner_range(chat),
                super::metadata::outgoing_hold_range(chat),
            ];
            for (low, high) in ranges {
                census
                    .execute(
                        "INSERT INTO temp.rc_meta_ranges VALUES (?1,?2,0)",
                        rusqlite::params![low, high],
                    )
                    .unwrap();
            }
            for key in records
                .progress_keys(chat)
                .chain(possible_progress.iter().map(|(key, _)| key.as_str()))
            {
                let (low, high) = crate::move_batches::batch_bounds(key);
                census
                    .execute(
                        "INSERT INTO temp.rc_meta_ranges VALUES (?1,?2,8)",
                        rusqlite::params![low, high],
                    )
                    .unwrap();
            }
        }
        let mut summaries = census
            .prepare(
                "SELECT id FROM compartments WHERE session_id IN (SELECT s FROM temp.rc_sessions)",
            )
            .unwrap();
        for row in summaries.query_map([], |row| row.get::<_, i64>(0)).unwrap() {
            for key in super::metadata::compartment_keys(row.unwrap()) {
                census
                    .execute("INSERT OR IGNORE INTO temp.rc_move_keys VALUES (?1)", [key])
                    .unwrap();
            }
        }
    }
}

/// How the chosen chats' rows of `table` are told apart in `context.db`,
/// as the delete finds them; `None` when the table holds none of them.
fn chosen_rows(table: &str) -> Option<String> {
    let chats = "session_id IN (SELECT s FROM temp.rc_sessions)";
    if table == "schema_migrations_meta" {
        return Some(
            "key IN (SELECT key FROM temp.rc_move_keys) OR EXISTS (
            SELECT 1 FROM temp.rc_meta_ranges r WHERE key >= r.low AND key < r.high
            AND (r.digits = 0 OR (length(key) = length(r.low)
            AND substr(key,-8) GLOB '[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]')))"
                .into(),
        );
    }
    if matches!(
        table,
        "message_history_fts_content" | "message_history_fts_docsize"
    ) {
        return Some("id IN (SELECT id FROM temp.rc_fts)".into());
    }
    let deleted = DELETED.iter().find(|deleted| deleted.name == table)?;
    Some(match deleted.scope {
        Scope::Harness("") | Scope::Session => chats.to_owned(),
        Scope::Harness(extra) => format!("{chats} AND ({extra})"),
        Scope::MessageText => return None,
        Scope::Publication | Scope::SourceSession => {
            "source_session_id IN (SELECT s FROM temp.rc_sessions)".into()
        }
        Scope::OfPublication => "publication_id IN (SELECT p FROM temp.rc_pubs)".into(),
        Scope::FactLink => "fact_id IN (SELECT id FROM temp.rc_facts) OR block_id IN (SELECT id FROM temp.rc_blocks)".into(),
    })
}

fn kept_install_receipts(conn: &Connection) -> u64 {
    conn.query_row(
        "SELECT count(*) FROM schema_migrations_meta
         WHERE key >= 'agent_data_install:' AND key < 'agent_data_install;'
         AND CASE WHEN json_valid(value) THEN json_extract(value, '$.state') = 'done'
           AND json_extract(value, '$.session') IN (SELECT s FROM temp.rc_sessions) END",
        [],
        |row| crate::store::read_unsigned(row, 0),
    )
    .unwrap()
}

/// One table's rows: of the chosen chats, and of everything else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Count {
    chosen: u64,
    other: u64,
}

/// Every table's rows, split into the chosen chats' and the rest. Virtual
/// tables are counted through their shadow tables. `chosen` says how a
/// table's rows of the chosen chats are found.
fn census(conn: &Connection, chosen: impl Fn(&str) -> Option<String>) -> BTreeMap<String, Count> {
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM main.sqlite_schema
              WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
                AND sql NOT LIKE 'CREATE VIRTUAL TABLE%' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut counts = BTreeMap::new();
    for table in tables {
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let total: i64 = conn
            .query_row(&format!("SELECT count(*) FROM main.{quoted}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        let mine: i64 = match chosen(&table) {
            Some(filter) => conn
                .query_row(
                    &format!("SELECT count(*) FROM main.{quoted} WHERE {filter}"),
                    [],
                    |row| row.get(0),
                )
                .unwrap(),
            None => 0,
        };
        counts.insert(
            table,
            Count {
                chosen: mine as u64,
                other: (total - mine) as u64,
            },
        );
    }
    counts
}

/// How the chosen chats' rows of a `sessions.db` table are found: by chat
/// id, and a long text no other chat refers to.
fn chosen_state(conn: &Connection, table: &str) -> Option<String> {
    if table == "state_texts" {
        return Some(
            "id IN (SELECT id FROM state_text_refs WHERE session IN (SELECT s FROM temp.rc_sessions))
             AND id NOT IN (SELECT id FROM state_text_refs WHERE session NOT IN (SELECT s FROM temp.rc_sessions))"
                .into(),
        );
    }
    has_session(conn, table).then(|| "session IN (SELECT s FROM temp.rc_sessions)".into())
}

/// Whether a `sessions.db` table has a `session` column.
fn has_session(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'session')",
        [table],
        |row| row.get(0),
    )
    .unwrap()
}

/// The full-text rowids of chat id `session`'s messages, oldest first.
fn message_rowids(conn: &Connection, session: &str) -> Vec<i64> {
    if !table_exists(conn, "message_fts_rowid_map") {
        return Vec::new();
    }
    conn.prepare(
        "SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id = ?1 ORDER BY fts_rowid",
    )
    .unwrap()
    .query_map([session], |row| row.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// One message's text from the full-text index, as stored.
fn message_text(conn: &Connection, rowid: i64) -> Option<Vec<u8>> {
    conn.prepare_cached("SELECT CAST(content AS BLOB) FROM message_history_fts WHERE rowid = ?1")
        .unwrap()
        .query_row([rowid], |row| row.get::<_, Option<Vec<u8>>>(0))
        .optional()
        .unwrap()
        .flatten()
}

/// The bytes of chat id `session`'s message text.
fn message_bytes(conn: &Connection, rowids: &[i64]) -> u64 {
    let mut statement = conn
        .prepare_cached(
            "SELECT COALESCE(length(CAST(content AS BLOB)), 0) FROM message_history_fts WHERE rowid = ?1",
        )
        .unwrap();
    rowids
        .iter()
        .map(|rowid| {
            statement
                .query_row([rowid], |row| row.get::<_, i64>(0))
                .optional()
                .unwrap()
                .unwrap_or(0) as u64
        })
        .sum()
}

/// How long a sampled fragment of a chat's text is.
const FRAGMENT: usize = 24;
/// How many fragments are sampled per chat.
const FRAGMENTS: usize = 5;

/// Candidate fragments of a chat's messages: [`FRAGMENT`] bytes from the
/// middle and the thirds of evenly spread messages, on character
/// boundaries, varied enough not to be filler. Kept in memory only.
fn candidates(conn: &Connection, rowids: &[i64]) -> Vec<String> {
    let mut found = Vec::new();
    let step = (rowids.len() / 40).max(1);
    for rowid in rowids.iter().step_by(step) {
        let Some(bytes) = message_text(conn, *rowid) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        if text.len() < FRAGMENT * 3 {
            continue;
        }
        for at in [text.len() / 3, text.len() / 2, text.len() * 2 / 3] {
            let end = at + FRAGMENT;
            if end > text.len() || !text.is_char_boundary(at) || !text.is_char_boundary(end) {
                continue;
            }
            let piece = &text[at..end];
            let distinct: BTreeSet<u8> = piece.bytes().collect();
            if distinct.len() >= 12 && !found.iter().any(|seen: &String| seen == piece) {
                found.push(piece.to_owned());
            }
        }
        if found.len() >= 30 {
            break;
        }
    }
    found
}

/// Fragments looked for in raw bytes. Each fragment is matched by itself:
/// fragments sampled from one value overlap, and a search that resumes
/// after each match would miss the second of two overlapping ones.
struct Needles {
    texts: Vec<Vec<u8>>,
    set: Option<regex::bytes::RegexSet>,
}

impl Needles {
    fn new(texts: Vec<String>) -> Self {
        Self::of_bytes(texts.into_iter().map(String::into_bytes).collect())
    }

    /// Needles of any bytes, text or not: each byte is matched as itself.
    fn of_bytes(texts: Vec<Vec<u8>>) -> Self {
        let set = (!texts.is_empty()).then(|| {
            regex::bytes::RegexSetBuilder::new(texts.iter().map(|text| literal(text)))
                .size_limit(1 << 30)
                .dfa_size_limit(1 << 30)
                .build()
                .unwrap()
        });
        Self { texts, set }
    }

    /// Which needles `bytes` holds, each found on its own.
    fn found_in(&self, bytes: &[u8], into: &mut BTreeSet<usize>) {
        if let Some(set) = &self.set {
            into.extend(set.matches(bytes));
        }
    }
}

/// A pattern that matches exactly `bytes`.
fn literal(bytes: &[u8]) -> String {
    let escaped: String = bytes.iter().map(|byte| format!("\\x{byte:02x}")).collect();
    format!("(?-u){escaped}")
}

/// Which needles a file's raw bytes hold, read in pieces that overlap by a
/// needle's length.
fn scan_file(path: &Path, needles: &Needles, into: &mut BTreeSet<usize>) {
    use std::io::Read;
    if needles.set.is_none() {
        return;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return;
    };
    let overlap = needles
        .texts
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .saturating_sub(1);
    let mut buffer = vec![0u8; 16 << 20];
    let mut carried = 0;
    loop {
        let read = file.read(&mut buffer[carried..]).unwrap();
        if read == 0 {
            break;
        }
        let filled = carried + read;
        needles.found_in(&buffer[..filled], into);
        let keep = overlap.min(filled);
        buffer.copy_within(filled - keep..filled, 0);
        carried = keep;
    }
}

/// How many copies of `piece` a file's raw bytes hold.
fn file_copies(path: &Path, piece: &[u8]) -> usize {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let pattern = regex::bytes::Regex::new(&literal(piece)).unwrap();
    let overlap = piece.len().saturating_sub(1);
    let mut buffer = vec![0u8; 16 << 20];
    let (mut carried, mut copies) = (0, 0);
    loop {
        let read = file.read(&mut buffer[carried..]).unwrap();
        if read == 0 {
            break;
        }
        let filled = carried + read;
        // A copy that ends in this piece starts before its carried tail,
        // which is too short to hold one, so none is counted twice.
        copies += pattern.find_iter(&buffer[..filled]).count();
        let keep = overlap.min(filled);
        buffer.copy_within(filled - keep..filled, 0);
        carried = keep;
    }
    copies
}

/// How many copies of `piece` the live rows of the database at `path` hold,
/// over every ordinary and shadow table.
fn live_copies(path: &Path, piece: &[u8]) -> usize {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let pattern = regex::bytes::Regex::new(&literal(piece)).unwrap();
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM pragma_table_list
              WHERE schema = 'main' AND type IN ('table', 'shadow')
                AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut copies = 0;
    for table in tables {
        let width = columns(&conn, &table).len();
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let mut statement = conn
            .prepare(&format!("SELECT * FROM main.{quoted}"))
            .unwrap();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for n in 0..width {
                if let Ok(
                    rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes),
                ) = row.get_ref(n)
                {
                    copies += pattern.find_iter(bytes).count();
                }
            }
        }
    }
    copies
}

/// Which needles a database or any of its sidecars holds.
fn scan_store(path: &Path, needles: &Needles) -> BTreeSet<usize> {
    let mut found = BTreeSet::new();
    for file in files_of(path) {
        scan_file(&file, needles, &mut found);
    }
    found
}

/// Where each of the needles `wanted` is in the store at `path` (after a
/// checkpoint, so the database file holds every page): in a live row, as
/// `table.column` and whose row it is (one of the deleted chats `chats`', another
/// chat's, or no chat's), or else only in a page no live row uses: a page
/// no table uses (a free page), or dead space inside a page a table uses,
/// with that table. Page owners come from SQLite's `dbstat` table; page
/// bytes are read from the file. Names and counts only, never text.
fn where_left(
    path: &Path,
    needles: &Needles,
    wanted: &BTreeSet<usize>,
    chats: &[&str],
) -> BTreeMap<usize, BTreeSet<String>> {
    let mut places: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    if wanted.is_empty() {
        return places;
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    // Live rows: every ordinary and shadow table, value by value.
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM pragma_table_list
              WHERE schema = 'main' AND type IN ('table', 'shadow')
                AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for table in tables {
        let names: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap()
            .query_map([&table], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let owner = ["session_id", "source_session_id", "session"]
            .iter()
            .find_map(|column| names.iter().position(|name| name == column))
            .or_else(|| {
                // A full-text index's content table names its columns c0,
                // c1, ... in the order of the index's own columns.
                let index = table.strip_suffix("_content")?;
                let at: i64 = conn
                    .query_row(
                        "SELECT cid FROM pragma_table_info(?1) WHERE name = 'session_id'",
                        [index],
                        |row| row.get(0),
                    )
                    .optional()
                    .unwrap()?;
                names.iter().position(|name| *name == format!("c{at}"))
            });
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let mut statement = conn
            .prepare(&format!("SELECT * FROM main.{quoted}"))
            .unwrap();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for (n, name) in names.iter().enumerate() {
                let mut hits = BTreeSet::new();
                match row.get_ref(n).unwrap() {
                    rusqlite::types::ValueRef::Text(bytes)
                    | rusqlite::types::ValueRef::Blob(bytes) => needles.found_in(bytes, &mut hits),
                    _ => continue,
                }
                for hit in hits.intersection(wanted) {
                    let whose = match owner.map(|at| row.get_ref(at).unwrap()) {
                        Some(rusqlite::types::ValueRef::Text(id))
                            if chats.iter().any(|chat| id == chat.as_bytes()) =>
                        {
                            "the deleted chat's row"
                        }
                        Some(rusqlite::types::ValueRef::Text(id))
                            if !id.iter().all(u8::is_ascii_whitespace) =>
                        {
                            "another chat's row"
                        }
                        _ => "a row of no chat",
                    };
                    places
                        .entry(*hit)
                        .or_default()
                        .insert(format!("live row: {table}.{name} ({whose})"));
                }
            }
        }
    }
    // Pages, for what no live row holds.
    let unplaced: BTreeSet<usize> = wanted
        .iter()
        .filter(|n| !places.contains_key(*n))
        .copied()
        .collect();
    if unplaced.is_empty() {
        return places;
    }
    let page_size: usize = conn
        .pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))
        .unwrap() as usize;
    let owners: Result<BTreeMap<i64, (String, String)>, String> = conn
        .prepare("SELECT pageno, name, pagetype FROM dbstat('main')")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
                .collect()
        })
        .map_err(|error| error.to_string());
    let bytes = std::fs::read(path).unwrap();
    for (index, page) in bytes.chunks(page_size).enumerate() {
        let mut hits = BTreeSet::new();
        needles.found_in(page, &mut hits);
        for hit in hits.intersection(&unplaced) {
            let pageno = index as i64 + 1;
            let place = match &owners {
                Ok(owners) => match owners.get(&pageno) {
                    Some((name, kind)) => {
                        format!("dead space inside a live {kind} page of {name}")
                    }
                    None => "a free page (no table uses it)".to_owned(),
                },
                Err(error) => format!("page {pageno}, owner unknown (dbstat: {error})"),
            };
            places.entry(*hit).or_default().insert(place);
        }
    }
    for hit in &unplaced {
        if !places.contains_key(hit) {
            let mut in_sidecars = BTreeSet::new();
            for file in files_of(path).iter().skip(1) {
                scan_file(file, needles, &mut in_sidecars);
            }
            let place = if in_sidecars.contains(hit) {
                "a sidecar file (-wal or -journal)"
            } else {
                "across a page boundary of the database file (not on one page)"
            };
            places.entry(*hit).or_default().insert(place.to_owned());
        }
    }
    places
}

/// How many fragments of each stored column (class) are sampled, at most.
const STORED_PER_CLASS: usize = 3;

/// [`FRAGMENT`] bytes at a third, half and two thirds of a stored value,
/// varied enough not to be filler: the value as the store keeps it, text
/// or encoded.
fn windows_of(value: &[u8]) -> Vec<Vec<u8>> {
    if value.len() < FRAGMENT * 3 {
        return Vec::new();
    }
    [value.len() / 3, value.len() / 2, value.len() * 2 / 3]
        .into_iter()
        .map(|at| value[at..at + FRAGMENT].to_vec())
        .filter(|piece| piece.iter().collect::<BTreeSet<_>>().len() >= 12)
        .collect()
}

/// The tables of a store, ordinary and shadow, with how the chosen chats'
/// rows of each are told apart (`None` when it holds none of them), on a
/// census connection whose `temp` tables name the chosen chats
/// ([`mark_chosen`]).
fn chosen_filters(conn: &Connection, store: &str) -> Vec<(String, Option<String>)> {
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM pragma_table_list
              WHERE schema = 'main' AND type IN ('table', 'shadow')
                AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    tables
        .into_iter()
        .map(|table| {
            let filter = if store == "context" {
                chosen_rows(&table)
            } else {
                chosen_state(conn, &table)
            };
            (table, filter)
        })
        .collect()
}

/// Stored-form fragments by class (`store.table.column`), and the ids of
/// the chosen chats' rows, as [`stored_samples`] returns them.
type StoredSamples = (Vec<(String, Vec<u8>)>, BTreeSet<Vec<u8>>);

/// Fragments of the chosen chats' rows as the stores keep them, by class
/// (`store.table.column`): up to [`STORED_PER_CLASS`] per class, from every
/// text or blob column of the rows the delete removes, in both stores.
/// Fragments any other row of either store also holds are left out, and so
/// are fragments not found in the store's file. Kept in memory only.
///
/// Also returns the ids those rows carry (the values of their id columns:
/// `session`, `id`, and names ending in `_id`, of at least eight
/// characters), so a fragment left after the delete can be told apart as an
/// id rather than text.
fn stored_samples(census: &[(&str, &Connection, &Path)]) -> StoredSamples {
    let mut samples: Vec<(String, Vec<u8>)> = Vec::new();
    let mut ids: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (store, conn, _) in census {
        for (table, filter) in chosen_filters(conn, store) {
            let Some(filter) = filter else { continue };
            let quoted = format!("\"{}\"", table.replace('"', "\"\""));
            let names = columns(conn, &table);
            let Ok(mut statement) = conn.prepare(&format!(
                "SELECT * FROM main.{quoted} WHERE {filter} LIMIT 500"
            )) else {
                continue;
            };
            let mut rows = statement.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                for (n, name) in names.iter().enumerate() {
                    let is_id = matches!(name.as_str(), "session" | "id") || name.ends_with("_id");
                    if is_id {
                        if let Ok(rusqlite::types::ValueRef::Text(value)) = row.get_ref(n) {
                            if value.len() >= 8 {
                                ids.insert(value.to_vec());
                            }
                        }
                    }
                    let class = format!("{store}.{table}.{name}");
                    let have = samples.iter().filter(|(c, _)| *c == class).count();
                    if have >= STORED_PER_CLASS {
                        continue;
                    }
                    let value = match row.get_ref(n) {
                        Ok(rusqlite::types::ValueRef::Text(bytes))
                        | Ok(rusqlite::types::ValueRef::Blob(bytes)) => bytes,
                        _ => continue,
                    };
                    for piece in windows_of(value).into_iter().take(STORED_PER_CLASS - have) {
                        if !samples.iter().any(|(_, seen)| *seen == piece) {
                            samples.push((class.clone(), piece));
                        }
                    }
                }
            }
        }
    }
    if samples.is_empty() {
        return (samples, ids);
    }
    // Left out: what any row the delete keeps also holds.
    let all = Needles::of_bytes(samples.iter().map(|(_, piece)| piece.clone()).collect());
    let mut elsewhere = BTreeSet::new();
    for (store, conn, _) in census {
        for (table, filter) in chosen_filters(conn, store) {
            let quoted = format!("\"{}\"", table.replace('"', "\"\""));
            let names = columns(conn, &table);
            let sql = match filter {
                Some(filter) => format!("SELECT * FROM main.{quoted} WHERE ({filter}) IS NOT 1"),
                None => format!("SELECT * FROM main.{quoted}"),
            };
            let Ok(mut statement) = conn.prepare(&sql) else {
                continue;
            };
            let mut rows = statement.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                for n in 0..names.len() {
                    if let Ok(
                        rusqlite::types::ValueRef::Text(bytes)
                        | rusqlite::types::ValueRef::Blob(bytes),
                    ) = row.get_ref(n)
                    {
                        all.found_in(bytes, &mut elsewhere);
                    }
                }
            }
        }
    }
    // Left out: what the store's file does not hold as one piece.
    let mut in_files = BTreeSet::new();
    for (_, _, path) in census {
        in_files.extend(scan_store(path, &all));
    }
    let samples = samples
        .into_iter()
        .enumerate()
        .filter(|(n, _)| !elsewhere.contains(n) && in_files.contains(n))
        .map(|(_, sample)| sample)
        .collect();
    (samples, ids)
}

/// The shape of a fragment's bytes, for a leftover described without its
/// text: `id-like` (one token of letters, digits, `_` or `-`), `prose`
/// (a space, or a run of two or more punctuation bytes), or `other`.
fn shape_of(piece: &[u8]) -> &'static str {
    if piece
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
    {
        return "id-like";
    }
    let punctuation_run = piece
        .windows(2)
        .any(|pair| pair.iter().all(u8::is_ascii_punctuation));
    if piece.contains(&b' ') || punctuation_run {
        "prose"
    } else {
        "other"
    }
}

/// One store file where a leftover fragment is: its name, its path, and the
/// places [`where_left`] found it in.
type FileLeftover<'a> = (String, &'a Path, BTreeSet<String>);

/// What the stored-form fragments still in the files after a checkpoint
/// are, one line each, without their text: length, shape, whether they
/// contain or are part of an id of the chosen chats' rows (the chat ids,
/// message ids and the like, `ids`), and for each store file where each is
/// left, the live rows holding it (`table.column`, and whose row) or the
/// page space it is in. A leftover that is an id, held only by live rows
/// of other or no chats, is an id the design keeps (the retire's records
/// name a deleted chat by its id) and is reported `kept by design`; it does
/// not count as left. For each file it also counts the copies the database
/// file holds and those its live rows hold, so a `kept by design` line says
/// whether a further copy (the deleted row's own) is left beside them.
/// Returns the lines, how many count as left, and how many of those look
/// like text.
fn stored_leftovers(
    stores: &[&Path],
    samples: &[(String, Vec<u8>)],
    ids: &BTreeSet<Vec<u8>>,
    chats: &[&str],
) -> (Vec<String>, usize, usize) {
    let needles = Needles::of_bytes(samples.iter().map(|(_, piece)| piece.clone()).collect());
    let mut found: BTreeMap<usize, Vec<FileLeftover>> = BTreeMap::new();
    for path in stores {
        let hits = scan_store(path, &needles);
        if hits.is_empty() {
            continue;
        }
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        for (n, places) in where_left(path, &needles, &hits, chats) {
            found
                .entry(n)
                .or_default()
                .push((name.clone(), *path, places));
        }
    }
    let (mut lines, mut left, mut text) = (Vec::new(), 0, 0);
    for (n, files) in found {
        let (class, piece) = &samples[n];
        let shape = shape_of(piece);
        let mut known_ids: Vec<&[u8]> = ids.iter().map(Vec::as_slice).collect();
        known_ids.extend(chats.iter().map(|chat| chat.as_bytes()));
        let id = known_ids.iter().any(|id| {
            id.windows(piece.len())
                .any(|window| window == piece.as_slice())
                || piece.windows(id.len().max(1)).any(|window| window == *id)
        });
        let places: Vec<&String> = files.iter().flat_map(|(_, _, places)| places).collect();
        let only_kept_rows = places.iter().all(|place| {
            place.starts_with("live row:") && !place.contains("the deleted chat's row")
        });
        let kept_by_design = shape == "id-like" && id && only_kept_rows;
        let held: Vec<String> = places
            .iter()
            .filter_map(|place| place.strip_prefix("live row: "))
            .filter_map(|place| place.split(' ').next())
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        // Beside the live rows' own copies, how many more the database
        // files hold: a live row holding the bytes does not show that the
        // deleted row's own copy is gone.
        let mut further = 0;
        let where_found: Vec<String> = files
            .iter()
            .map(|(file, path, places)| {
                let in_file = file_copies(path, piece);
                let in_rows = live_copies(path, piece);
                further += in_file.saturating_sub(in_rows);
                format!(
                    "{file}: {}; {in_file} copies in the file, {in_rows} in live rows",
                    places.iter().cloned().collect::<Vec<_>>().join("; ")
                )
            })
            .collect();
        let verdict = if kept_by_design {
            format!(
                "kept by design: {}; {further} further copies beside the live rows'",
                held.join(", ")
            )
        } else {
            left += 1;
            if shape == "prose" {
                text += 1;
                "LEFT, looks like text: a finding".to_owned()
            } else {
                "left".to_owned()
            }
        };
        lines.push(format!(
            "fragment of {class}: {} bytes, {shape}, {} an id of the chosen chats' rows; {}; {verdict}",
            piece.len(),
            if id { "part of or containing" } else { "not" },
            where_found.join(" | ")
        ));
    }
    (lines, left, text)
}

/// For each file of both stores (the database and its write-ahead log), how
/// many of the stored samples of each class it still holds: lines of
/// `file class: left of sampled`, only for classes with any left, and one
/// total line per file. No bytes are printed.
fn stored_left(stores: &[&Path], samples: &[(String, Vec<u8>)]) -> Vec<String> {
    let needles = Needles::of_bytes(samples.iter().map(|(_, piece)| piece.clone()).collect());
    let mut lines = Vec::new();
    for path in stores {
        for file in [path.to_path_buf(), sidecar_of(path, "-wal")] {
            let name = file
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            let mut hits = BTreeSet::new();
            scan_file(&file, &needles, &mut hits);
            let mut classes: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
            for (n, (class, _)) in samples.iter().enumerate() {
                let entry = classes.entry(class.as_str()).or_default();
                entry.1 += 1;
                if hits.contains(&n) {
                    entry.0 += 1;
                }
            }
            for (class, (left, sampled)) in &classes {
                if *left > 0 {
                    lines.push(format!("{name} {class}: {left} of {sampled} left"));
                }
            }
            lines.push(format!(
                "{name}: {} of {} stored-form fragments left",
                hits.len(),
                samples.len()
            ));
        }
    }
    lines
}

/// The needles any message of a chat other than the chosen ones holds
/// (`chosen` are the chosen chats' full-text rowids): one pass over the
/// message index.
fn held_by_other_messages(
    conn: &Connection,
    chosen: &BTreeSet<i64>,
    needles: &Needles,
) -> BTreeSet<usize> {
    let mut found = BTreeSet::new();
    if !table_exists(conn, "message_history_fts") {
        return found;
    }
    let mut statement = conn
        .prepare("SELECT rowid, CAST(content AS BLOB) FROM message_history_fts")
        .unwrap();
    let mut rows = statement.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let rowid: i64 = row.get(0).unwrap();
        if chosen.contains(&rowid) {
            continue;
        }
        if let Ok(Some(bytes)) = row.get::<_, Option<Vec<u8>>>(1) {
            needles.found_in(&bytes, &mut found);
        }
    }
    found
}

/// The harness chat id `session` is stored under, as far as the stores say.
fn harness_of(conn: &Connection, store: &Store, session: &str) -> String {
    for table in [
        "session_meta",
        "message_history_index",
        "tags",
        "compartments",
    ] {
        if !table_exists(conn, table) {
            continue;
        }
        let found: Option<String> = conn
            .query_row(
                &format!("SELECT harness FROM {table} WHERE session_id = ?1 AND harness IS NOT NULL LIMIT 1"),
                [session],
                |row| row.get(0),
            )
            .optional()
            .unwrap_or(None);
        if let Some(harness) = found.filter(|harness| !harness.trim().is_empty()) {
            return harness;
        }
    }
    store
        .session_holders(session)
        .ok()
        .and_then(|holders| holders.into_iter().next())
        .map_or_else(|| "unknown".into(), |(_, harness)| harness)
}

/// Chats by how many messages the full-text index holds of them, most
/// first.
fn by_messages(conn: &Connection, limit: usize) -> Vec<(String, i64)> {
    if !table_exists(conn, "message_fts_rowid_map") {
        return Vec::new();
    }
    conn.prepare(
        "SELECT session_id, count(*) FROM message_fts_rowid_map
          WHERE session_id IS NOT NULL AND trim(session_id) <> ''
          GROUP BY session_id ORDER BY 2 DESC, 1 LIMIT ?1",
    )
    .unwrap()
    .query_map([limit as i64], |row| Ok((row.get(0)?, row.get(1)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The chat whose facts have the most quotes in kept memory history: the
/// tie the delete's evidence scrub follows (history row, its decision's
/// receipt, the fact, the fact's publication, the chat).
fn with_quoted_facts(conn: &Connection) -> Option<String> {
    let needed = [
        "memory_history",
        "memory_decision_receipts",
        "memory_pending_facts",
        "memory_publications",
    ];
    if !needed.iter().all(|table| table_exists(conn, table)) {
        return None;
    }
    conn.query_row(
        "SELECT p.source_session_id FROM memory_history h
           JOIN memory_decision_receipts r ON r.decision_key = h.decision_key
           JOIN memory_pending_facts f ON f.id = r.fact_id
           JOIN memory_publications p ON p.publication_id = f.publication_id
          WHERE h.evidence_json LIKE '%\"text\"%'
            AND p.source_session_id IS NOT NULL AND trim(p.source_session_id) <> ''
          GROUP BY p.source_session_id ORDER BY count(*) DESC, 1 LIMIT 1",
        [],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

/// A chat the context store holds and `sessions.db` does not: the one with
/// the most messages among them, else any with per-session state.
fn context_only(conn: &Connection, store: &Store, taken: &BTreeSet<String>) -> Option<String> {
    let mut candidates: Vec<String> = by_messages(conn, 5_000)
        .into_iter()
        .map(|(session, _)| session)
        .collect();
    if table_exists(conn, "session_meta") {
        candidates.extend(
            conn.prepare("SELECT session_id FROM session_meta WHERE trim(session_id) <> '' ORDER BY session_id LIMIT 5000")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(Result::unwrap),
        );
    }
    candidates.into_iter().find(|session| {
        !taken.contains(session)
            && store
                .session_holders(session)
                .is_ok_and(|holders| holders.is_empty())
    })
}

/// A chat the move journal copy names, which the stores hold.
fn journal_named(
    journal: &Journal,
    conn: &Connection,
    store: &Store,
    taken: &BTreeSet<String>,
) -> Option<String> {
    let contents = journal.contents()?;
    let named: BTreeSet<String> = contents
        .sessions
        .iter()
        .map(|entry| entry.session.clone())
        .chain(
            contents
                .cuts
                .values()
                .flat_map(|cut| cut.imported.iter().map(|one| one.session.clone())),
        )
        .filter(|session| !session.trim().is_empty())
        .collect();
    named.into_iter().find(|session| {
        !taken.contains(session)
            && stored_in(conn, store, session)
                .is_ok_and(|(tables, holders)| !tables.is_empty() || !holders.is_empty())
    })
}

/// The columns of `table`, hidden and generated ones included.
fn columns(conn: &Connection, table: &str) -> Vec<String> {
    conn.prepare("SELECT name FROM pragma_table_xinfo(?1)")
        .unwrap()
        .query_map([table], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Every table the "store fully known" check does not know, with its
/// columns or the difference in them, and the triggers it does not know
/// (by name and table, as the check compares them): `unknown triggers:
/// none`, or their names with their tables. `store` is `context` or
/// `sessions`.
fn unknown_schema(conn: &Connection, store: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let known = crate::retire::decide::known_tables(store);
    for table in crate::retire::decide::unknown_tables_in(conn, store).unwrap() {
        if crate::retire::decide::trigger_entry(&table).is_some() {
            continue;
        }
        let found = columns(conn, &table);
        match known.get(table.as_str()) {
            None => lines.push(format!(
                "{store}.{table}: table not known by name; columns {found:?}"
            )),
            Some(expected) => {
                let extra: Vec<&String> = found
                    .iter()
                    .filter(|column| !expected.contains(column.as_str()))
                    .collect();
                let missing: Vec<&&str> = expected
                    .iter()
                    .filter(|column| !found.contains(&(**column).to_owned()))
                    .collect();
                lines.push(format!(
                    "{store}.{table}: known table with other columns; in the store only {extra:?}; in the inventory only {missing:?}"
                ));
            }
        }
    }
    let triggers = crate::retire::decide::unknown_triggers_in(conn, store).unwrap();
    if triggers.is_empty() {
        lines.push(format!("{store} unknown triggers: none"));
    } else {
        let named: Vec<String> = triggers
            .iter()
            .map(|(trigger, table)| format!("{trigger} on {table}"))
            .collect();
        lines.push(format!("{store} unknown triggers: {}", named.join(", ")));
    }
    lines
}

/// Print one line of the rehearsal, with the seconds since it started.
fn say(step: &str, started: Instant, text: impl std::fmt::Display) {
    println!(
        "REHEARSAL {step} [{:.1}s] {text}",
        started.elapsed().as_secs_f64()
    );
}

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}; see the module comment"))
}

/// A number field of a module log line (`name=value`).
fn field(line: &str, name: &str) -> Option<u64> {
    line.split(&format!("{name}="))
        .nth(1)?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// A chat the rehearsal treats as a retired agent's.
struct Chosen {
    harness: String,
    session: String,
    /// Why it was chosen.
    why: String,
    /// The stand-in list's entries for its chat id, naming the retired
    /// agent the stand-in list gives it.
    entries: Vec<RetiredChat>,
}

/// The rehearsal's stand-in for one of Entorhinal's entries, shaped as the
/// samples give them, naming `agent` as both the agent the chat was started
/// under and the retired one.
fn entry(spec: &Spec, agent: &str) -> RetiredChat {
    let mut entry = RetiredChat {
        retired_agent_id: agent.into(),
        agent_id: agent.into(),
        opened_here: true,
        harness: None,
        session: None,
        ref_kind: "rehearsal".into(),
        reference: String::new(),
        role: None,
        also_held_by: Vec::new(),
    };
    match spec {
        Spec::Opened {
            harness,
            session,
            held_by,
        } => {
            entry.harness = Some(harness.clone());
            entry.session = Some(session.clone());
            entry.reference = format!("rehearsal-{harness}-{session}");
            if let Some((agent, harness)) = held_by {
                entry.also_held_by.push(crate::retire::listing::HeldBy {
                    agent_id: agent.clone(),
                    harness: harness.clone(),
                });
            }
        }
        Spec::Unopened {
            ref_kind,
            reference,
        } => {
            entry.opened_here = false;
            entry.ref_kind = ref_kind.clone();
            entry.reference = reference.clone();
        }
    }
    entry
}

/// The activated imports of the move journal copy, if there is one.
fn imports_of(journal: Option<&Journal>) -> Vec<crate::agent_data::journal::Import> {
    match journal.map(Journal::activated_imports) {
        Some(Imports::Read(imports)) => imports,
        Some(other) => panic!("the move journal copy can't be read: {other:?}"),
        None => Vec::new(),
    }
}

/// The chats to rehearse on: the ones `MC_RETIRE_CHATS` names, or `pick`
/// chosen by the rehearsal.
fn choose(
    conn: &Connection,
    store: &Store,
    journal: Option<&Journal>,
    journal_path: &Path,
    named: Option<String>,
    pick: Option<usize>,
) -> Vec<(String, String, String, Vec<Spec>)> {
    if let Some(named) = named {
        let specs = parse_entries(&named).unwrap_or_else(|error| panic!("{error}"));
        let imports = imports_of(journal);
        // Each chat id with the entries that name it.
        let mut chats: Vec<(String, String, Vec<Spec>)> = Vec::new();
        for spec in specs {
            let found: Vec<(String, String)> = match &spec {
                Spec::Opened {
                    harness, session, ..
                } => vec![(harness.clone(), session.clone())],
                Spec::Unopened {
                    ref_kind,
                    reference,
                } => imports
                    .iter()
                    .filter(|one| one.ref_kind == *ref_kind && one.reference == *reference)
                    .map(|one| (one.harness.clone(), one.session.clone()))
                    .collect(),
            };
            if found.is_empty() {
                panic!("refusing: {spec:?} names no activated import in the move journal copy");
            }
            for (harness, session) in found {
                match chats.iter_mut().find(|(_, known, _)| *known == session) {
                    Some((_, _, specs)) => specs.push(spec.clone()),
                    None => chats.push((harness, session, vec![spec.clone()])),
                }
            }
        }
        let pairs: Vec<(String, String)> = chats
            .iter()
            .map(|(harness, session, _)| (harness.clone(), session.clone()))
            .collect();
        check_chosen(conn, store, &pairs).unwrap_or_else(|error| panic!("{error}"));
        return chats
            .into_iter()
            .map(|(harness, session, specs)| {
                (harness, session, "named in MC_RETIRE_CHATS".into(), specs)
            })
            .collect();
    }
    let wanted = pick.expect("MC_RETIRE_PICK");
    let mut taken = BTreeSet::new();
    let mut picked: Vec<(String, String)> = Vec::new();
    let mut take = |session: Option<String>, why: &str, picked: &mut Vec<(String, String)>| {
        if picked.len() >= wanted {
            return;
        }
        match session {
            Some(session) if taken.insert(session.clone()) => picked.push((session, why.into())),
            Some(_) => {}
            None => println!("REHEARSAL 2-pick no chat found that {why}"),
        }
    };
    let largest = by_messages(conn, 1).into_iter().next().map(|(s, _)| s);
    take(largest, "has the most messages", &mut picked);
    take(
        with_quoted_facts(conn),
        "has facts quoted in kept memory history",
        &mut picked,
    );
    let only = context_only(
        conn,
        store,
        &picked.iter().map(|(s, _)| s.clone()).collect(),
    );
    take(only, "is only in the context store", &mut picked);
    match journal {
        Some(journal) => {
            let taken_now = picked.iter().map(|(s, _)| s.clone()).collect();
            take(
                journal_named(journal, conn, store, &taken_now),
                "a move journal names",
                &mut picked,
            );
        }
        None => println!(
            "REHEARSAL 2-pick no move journal copy at {}: no chat a move journal names was picked",
            journal_path.display()
        ),
    }
    for (session, _) in by_messages(conn, wanted + picked.len() + 1) {
        take(Some(session), "is next by message count", &mut picked);
    }
    picked
        .into_iter()
        .map(|(session, why)| {
            let harness = harness_of(conn, store, &session);
            let spec = Spec::Opened {
                harness: harness.clone(),
                session: session.clone(),
                held_by: None,
            };
            (harness, session, why, vec![spec])
        })
        .collect()
}

/// The time it takes to index one message of a new chat, from 2,000
/// messages in pages of 100 as the background indexer writes them. The
/// chat's rows are deleted again after.
fn index_cost(conn: &mut Connection, harness: &str) -> Duration {
    use cortexkit_role_compaction::part::{Part, PartBody};
    use cortexkit_role_compaction::read::{Entry, Role as Speaker};
    const PROBE: &str = "rehearsal-index-probe";
    const MESSAGES: u64 = 2_000;
    let entries = |from: u64| -> Vec<Entry> {
        (from..from + 100)
            .map(|n| {
                Entry::new(
                    n,
                    format!("m-{n}"),
                    Speaker::User,
                    n,
                    vec![Part::new(
                        format!("p{n}"),
                        PartBody::Text {
                            text: format!("a searchable line of the rehearsal probe {n}").into(),
                        },
                    )],
                )
            })
            .collect()
    };
    let started = Instant::now();
    for page in 0..MESSAGES / 100 {
        crate::search::messages::index(conn, harness, PROBE, &entries(page * 100 + 1)).unwrap();
    }
    let took = started.elapsed() / MESSAGES as u32;
    crate::retire::delete::delete_session(
        conn,
        crate::retire::delete::Target {
            session: PROBE,
            agent: "rehearsal-probe",
        },
    )
    .unwrap();
    took
}

/// `PRAGMA quick_check` and `foreign_key_check` of a store.
fn checks(path: &Path) -> String {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let quick: Vec<String> = conn
        .prepare("PRAGMA quick_check")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let foreign: Vec<String> = conn
        .prepare("SELECT \"table\" FROM pragma_foreign_key_check")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let tables: BTreeSet<&String> = foreign.iter().collect();
    format!(
        "quick_check {quick:?}; foreign_key_check {} rows (tables {tables:?})",
        foreign.len()
    )
}

fn checkpoint(path: &Path) {
    Connection::open(path)
        .unwrap()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
}

/// Run a retire on copies of a real store pair; see the module comment.
#[tokio::test(start_paused = true)]
#[ignore = "a rehearsal on copies of a real store pair; run by hand with MC_RETIRE_* (see the module comment)"]
async fn retire_rehearse_on_store_copies() {
    let started = Instant::now();
    let mut summary: Vec<String> = Vec::new();
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let scratch = scratch_root();
    let guard = |name: &str| {
        guarded_copy(&required(name), &scratch, &home).unwrap_or_else(|error| panic!("{error}"))
    };
    let context = guard("MC_RETIRE_CONTEXT_COPY");
    let sessions = guard("MC_RETIRE_SESSIONS_COPY");
    assert_ne!(context, sessions, "the two copies must be two files");
    let named = std::env::var("MC_RETIRE_CHATS").ok();
    let pick = std::env::var("MC_RETIRE_PICK")
        .ok()
        .map(|n| n.parse::<usize>().expect("MC_RETIRE_PICK is a number"));
    assert!(
        named.is_some() != pick.is_some(),
        "set exactly one of MC_RETIRE_CHATS and MC_RETIRE_PICK"
    );
    say(
        "0-guard",
        started,
        format!(
            "context copy {}; sessions copy {}",
            context.display(),
            sessions.display()
        ),
    );

    // 1. Open and upgrade with the real upgrade path, as a start does.
    let step = Instant::now();
    let sizes_before = (size_of(&context), size_of(&sessions));
    let versions = |context: &Path, sessions: &Path| -> (i64, i64) {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
        let c = Connection::open_with_flags(context, flags).unwrap();
        let s = Connection::open_with_flags(sessions, flags).unwrap();
        (
            crate::context_db::live_schema_version(&c).unwrap(),
            s.pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap(),
        )
    };
    let before = versions(&context, &sessions);
    let opened = Instant::now();
    let db = crate::context_db::ContextDb::open(&context).unwrap_or_else(|error| panic!("{error}"));
    let upgrade = opened.elapsed();
    let settled = db.settle_retire_fence().unwrap();
    drop(db);
    let store = Arc::new(Store::open(&sessions).unwrap_or_else(|error| panic!("{error}")));
    let after = versions(&context, &sessions);
    let line = format!(
        "context.db {} -> {} (upgrade {:.1}s; start's fence settle: {settled:?}); sessions.db {} -> {}; {:.1}s",
        before.0,
        after.0,
        upgrade.as_secs_f64(),
        before.1,
        after.1,
        step.elapsed().as_secs_f64()
    );
    say("1-open", started, &line);
    summary.push(format!("step 1 open and upgrade: {line}"));
    let mut conn = Connection::open(&context).unwrap();
    conn.busy_timeout(Duration::from_secs(30)).unwrap();
    let sessions_read =
        Connection::open_with_flags(&sessions, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut unknown = unknown_schema(&conn, "context");
    unknown.extend(unknown_schema(&sessions_read, "sessions"));
    drop(sessions_read);
    for line in &unknown {
        say("1-unknown", started, line);
    }
    let unknown_context = crate::retire::decide::unknown_tables(&conn).unwrap();
    let unknown_sessions = store.unknown_tables().unwrap();
    say(
        "1-unknown",
        started,
        format!(
            "{} tables and triggers this build does not know (context {unknown_context:?}, sessions {unknown_sessions:?})",
            unknown_context.len() + unknown_sessions.len()
        ),
    );
    summary.push(format!(
        "step 1 not known to the 'store fully known' check (tables and triggers): context {unknown_context:?}; sessions {unknown_sessions:?} (see 1-unknown)"
    ));

    // 2. The chats, and what the decision would do with each.
    let step = Instant::now();
    let journal_path = crate::agent_data::journal::path(&context);
    let journal = journal_copy(&context, &scratch, &home);
    let chosen: Vec<Chosen> = choose(&conn, &store, journal.as_ref(), &journal_path, named, pick)
        .into_iter()
        .map(|(harness, session, why, specs)| {
            let records = rows::stamps(&conn, &session).unwrap();
            let agent = records.first().map_or_else(
                || "rehearsal-retired-agent".to_owned(),
                |(_, _, agent)| agent.clone(),
            );
            let entries = specs.iter().map(|spec| entry(spec, &agent)).collect();
            Chosen {
                harness,
                session,
                why,
                entries,
            }
        })
        .collect();
    assert!(!chosen.is_empty(), "no chat to rehearse on");
    let host = Arc::new(RehearsalHost {
        conn: Mutex::new(Connection::open_in_memory().unwrap()),
        store: Arc::clone(&store),
        journal,
        gate: crate::agent_data::gate::Gate::default(),
        discards: Mutex::default(),
        sessions_longest: Mutex::default(),
        sessions_writes: Mutex::default(),
    });
    let mut rowids: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut text_bytes: BTreeMap<String, u64> = BTreeMap::new();
    for chat in &chosen {
        let ids = message_rowids(&conn, &chat.session);
        let bytes = message_bytes(&conn, &ids);
        let records = rows::stamps(&conn, &chat.session).unwrap();
        let state = rows::decided(&conn, &chat.session).unwrap();
        let entries = &chat.entries;
        // Every holder of the chat id here, and whether the list covers it
        // (as the round checks it, with plain reads).
        let imports = imports_of(host.journal.as_ref());
        let holders = crate::retire::holders::Holders {
            context: crate::retire::holders::harness_tables(&conn)
                .unwrap()
                .iter()
                .flat_map(|table| {
                    crate::retire::holders::table_harnesses(&conn, table, &chat.session).unwrap()
                })
                .collect(),
            sessions: store.session_holders(&chat.session).unwrap(),
            imports: imports
                .into_iter()
                .filter(|one| one.session == chat.session)
                .collect(),
        };
        let missing = crate::retire::holders::uncovered(&chat.session, &holders, entries);
        let line = format!(
            "chat {}: holders: context.db harnesses {:?}; sessions.db {:?}; activated imports {:?}; not covered by the list: {missing:?}",
            chat.session,
            holders.context,
            holders.sessions,
            holders
                .imports
                .iter()
                .map(|one| format!("{}:{} under {}", one.ref_kind, one.reference, one.harness))
                .collect::<Vec<_>>()
        );
        say("2-holders", started, &line);
        summary.push(format!("step 2 {line}"));
        let decision = match state.as_ref().map(|(state, _)| state.as_str()) {
            Some(state @ ("deleting" | "deleted" | "parked")) => {
                format!("already {state}: a cut-off delete is finished, a finished one is left")
            }
            _ => match crate::retire::round::judge(true, entries, &records) {
                Some(reason) => format!("left stored: {reason} (records {} name other agents)", records.len()),
                None if !unknown_context.is_empty() || !unknown_sessions.is_empty() => format!(
                    "left stored: {} (tables this build does not fully know: context {unknown_context:?}, sessions {unknown_sessions:?})",
                    crate::retire::decide::STORE_NOT_KNOWN
                ),
                None if host.frozen(&chat.session) => {
                    "later: a move holds it; it is tried at a later round".into()
                }
                None if !missing.is_empty() => format!(
                    "left stored: {} (a holder here the list does not cover)",
                    crate::retire::deciding::HOLDER_NOT_LISTED
                ),
                None => format!(
                    "delete: listed twice a minute apart, caught up, held by no other agent, every holder here covered, {} record(s) of who started it name the listed agent, both stores fully known",
                    records.len()
                ),
            },
        };
        let line = format!(
            "chat {}:{} ({}): {} messages, {bytes} bytes of message text; decision: {decision}",
            chat.harness,
            chat.session,
            chat.why,
            ids.len()
        );
        say("2-decide", started, &line);
        summary.push(format!("step 2 {line}"));
        rowids.insert(chat.session.clone(), ids);
        text_bytes.insert(chat.session.clone(), bytes);
    }
    summary.push(format!(
        "step 2 wall time {:.1}s",
        step.elapsed().as_secs_f64()
    ));

    // 3. Before the delete: every table's rows, and fragments of each
    // chat's text to look for in the files afterwards.
    let step = Instant::now();
    let sessions_of: BTreeSet<String> = chosen.iter().map(|chat| chat.session.clone()).collect();
    let census_context = Connection::open(&context).unwrap();
    census_context
        .busy_timeout(Duration::from_secs(30))
        .unwrap();
    mark_chosen(&census_context, &sessions_of, &chosen);
    let census_sessions = Connection::open(&sessions).unwrap();
    census_sessions
        .busy_timeout(Duration::from_secs(30))
        .unwrap();
    mark_chosen(&census_sessions, &sessions_of, &chosen);
    let context_before = census(&census_context, chosen_rows);
    let sessions_before = census(&census_sessions, |table| {
        chosen_state(&census_sessions, table)
    });
    let mut candidates_of: Vec<(String, String)> = Vec::new();
    for chat in &chosen {
        for piece in candidates(&conn, &rowids[&chat.session]) {
            candidates_of.push((chat.session.clone(), piece));
        }
    }
    let all = Needles::new(
        candidates_of
            .iter()
            .map(|(_, piece)| piece.clone())
            .collect(),
    );
    let chosen_rowids: BTreeSet<i64> = rowids.values().flatten().copied().collect();
    let elsewhere = held_by_other_messages(&conn, &chosen_rowids, &all);
    let in_file = scan_store(&context, &all);
    let mut fragments: Vec<(String, String)> = Vec::new();
    for (n, (session, piece)) in candidates_of.iter().enumerate() {
        let have = fragments.iter().filter(|(s, _)| s == session).count();
        if have < FRAGMENTS && !elsewhere.contains(&n) && in_file.contains(&n) {
            fragments.push((session.clone(), piece.clone()));
        }
    }
    drop(all);
    let needles = Needles::new(fragments.iter().map(|(_, piece)| piece.clone()).collect());
    for chat in &chosen {
        say(
            "3-before",
            started,
            format!(
                "chat {}: {} fragments of {FRAGMENT} bytes sampled ({} candidates; those another chat's messages hold, or not found in the file's bytes, are left out)",
                chat.session,
                fragments.iter().filter(|(s, _)| *s == chat.session).count(),
                candidates_of.iter().filter(|(s, _)| *s == chat.session).count()
            ),
        );
    }
    drop(candidates_of);
    // Beside the message text: fragments of the chosen chats' rows in the
    // form the stores keep them (app transcripts, state texts, and any
    // encoded column), so the search below can see them too.
    let (stored, stored_ids) = stored_samples(&[
        ("context", &census_context, context.as_path()),
        ("sessions", &census_sessions, sessions.as_path()),
    ]);
    let stored_classes: BTreeSet<&str> = stored.iter().map(|(class, _)| class.as_str()).collect();
    say(
        "3-before",
        started,
        format!(
            "{} stored-form fragments of {FRAGMENT} bytes sampled in {} classes (those any kept row also holds, or not found in the files, are left out)",
            stored.len(),
            stored_classes.len()
        ),
    );
    let before_wall = step.elapsed();
    say(
        "3-before",
        started,
        format!("counted and sampled in {:.1}s", before_wall.as_secs_f64()),
    );

    // 3. The delete, as a round runs it: two complete reads a minute apart
    // on the paused clock.
    let step = Instant::now();
    let meter_state = Arc::new(Mutex::new(Meter::default()));
    meter(&mut conn, &meter_state);
    *host.conn.lock().unwrap() = conn;
    let log = crate::test_log::capture();
    let entries: Vec<RetiredChat> = chosen
        .iter()
        .flat_map(|chat| chat.entries.clone())
        .collect();
    let listed = Listed::with([Listing::Complete {
        chats: entries,
        caught_up: true,
    }]);
    let retire = Retire::new(Arc::clone(&listed), Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    retire.check().await;
    let delete_wall = step.elapsed();
    meter_state.lock().unwrap().fenced = false;
    let log_text = log.text();
    drop(log);
    let (statements, fence_writes, longest_tx, longest_hold) = {
        let meter = meter_state.lock().unwrap();
        (
            meter.fence_statements,
            meter.fence_writes,
            meter.longest_transaction,
            meter.longest_hold,
        )
    };
    let conn_guard = host.conn.lock().unwrap();
    let mut states = BTreeMap::new();
    for chat in &chosen {
        let state = rows::decided(&conn_guard, &chat.session)
            .unwrap()
            .map_or_else(|| "untouched".to_owned(), |(state, _)| state);
        let reason: Option<String> = conn_guard
            .query_row(
                "SELECT reason FROM retire_chats WHERE session = ?1",
                [&chat.session],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
            .flatten();
        states.insert(
            chat.session.clone(),
            format!(
                "{state}{}",
                reason.map(|r| format!(":{r}")).unwrap_or_default()
            ),
        );
    }
    let pending: BTreeMap<String, usize> = rows::pending_discards(&conn_guard)
        .unwrap()
        .into_iter()
        .filter(|(session, _)| sessions_of.contains(session))
        .map(|(session, refs)| (session, refs.len()))
        .collect();
    let fenced: i64 = chosen
        .iter()
        .map(|chat| {
            conn_guard
                .query_row(
                    "SELECT fenced_writes FROM retire_chats WHERE session = ?1",
                    [&chat.session],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .unwrap()
                .unwrap_or(0)
        })
        .sum();
    drop(conn_guard);
    assert!(
        host.discards.lock().unwrap().is_empty(),
        "a rehearsal never asks Engram"
    );
    let deleted_lines: Vec<&str> = log_text
        .lines()
        .filter(|line| line.contains("deleted a retired agent's chat data for one chat"))
        .collect();
    let line = format!(
        "{:.1}s; chats now {states:?}; Entorhinal reads {}; Engram discards recorded and not sent {pending:?}",
        delete_wall.as_secs_f64(),
        listed.reads()
    );
    say("3-delete", started, &line);
    summary.push(format!("step 3 delete: {line}"));
    for line in &deleted_lines {
        let session = line
            .split("session=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or("?");
        let numbers: Vec<String> = [
            "context_rows",
            "orphan_move_batches",
            "excerpts_cleared",
            "copies_cleared",
            "quotes_removed",
            "clause_evidence_rows",
            "sessions_rows",
            "transactions",
            "longest_transaction_ms",
            "elapsed_ms",
        ]
        .iter()
        .map(|name| {
            format!(
                "{name}={}",
                field(line, name).map_or("?".into(), |n| n.to_string())
            )
        })
        .collect();
        let raw = |name: &str| {
            line.split(&format!("{name}="))
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or("?")
                .to_owned()
        };
        let first = match raw("longest_first_batch").as_str() {
            "true" => "its step's first batch, before the bound had a measurement",
            "false" => "a later batch of its step",
            _ => "?",
        };
        let line = format!(
            "chat {session}: {}; longest transaction: step {}, {} rows, {first}",
            numbers.join(" "),
            raw("longest_step"),
            raw("longest_rows")
        );
        say("3-delete", started, &line);
        summary.push(format!("step 3 module log {line}"));
    }
    for line in log_text.lines().filter(|line| {
        line.contains("ck-mc: retire:") && (line.contains("WARN") || line.contains("ERROR"))
    }) {
        // Warnings name ids and reasons, never text.
        say("3-warning", started, line);
    }
    summary.push(format!(
        "step 3 longest single write transaction: context.db {:.1} ms, sessions.db {:.1} ms (one transaction per chat holder cleared, {} of them)",
        longest_tx.as_secs_f64() * 1e3,
        host.sessions_longest.lock().unwrap().as_secs_f64() * 1e3,
        host.sessions_writes.lock().unwrap()
    ));
    summary.push(format!(
        "step 3 longest write-lock hold: context.db {:.1} ms, sessions.db {:.1} ms (the clear's whole transaction)",
        longest_hold.as_secs_f64() * 1e3,
        host.sessions_longest.lock().unwrap().as_secs_f64() * 1e3
    ));
    summary.push(format!(
        "step 3 statements on context.db while the fence stood (from raising it to the end of the delete): {statements}, of them writes {fence_writes}; writes the fence dropped (fenced_writes): {fenced}"
    ));

    // After the delete: rows, and the sampled text in the files.
    let step = Instant::now();
    let context_after = census(&census_context, chosen_rows);
    let move_snapshot = super::move_records::MoveRecords::read(&census_context).unwrap();
    let suspect = chosen
        .iter()
        .filter(|chat| {
            move_snapshot
                .unowned_legacy_at(&crate::move_in::fence_key(&chat.harness, &chat.session))
        })
        .count();
    if suspect > 0 {
        let line =
            format!("legacy fences with unproved ownership may hold summary text: {suspect}");
        say("4-check", started, &line);
        summary.push(format!("step 4 {line}"));
    }
    let kept = kept_install_receipts(&census_context);
    let line =
        format!("agent_data_install: cross-computer install receipts kept by design: {kept}");
    say("4-check", started, &line);
    summary.push(format!("step 4 {line}"));
    let sessions_after = census(&census_sessions, |table| {
        chosen_state(&census_sessions, table)
    });
    let dispositions: BTreeMap<String, String> = crate::retire::decide::SCHEMA_INVENTORY
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let store = fields.next()?;
            let table = fields.next()?;
            Some((format!("{store}.{table}"), fields.next()?.to_owned()))
        })
        .collect();
    let mut deleted_rows = Vec::new();
    let mut differing = Vec::new();
    let mut outside = Vec::new();
    // Full-text indexes keep their words, settings and segments in shadow
    // tables whose rows belong to no one chat; deleting a chat's messages
    // rewrites them.
    let shadows: BTreeSet<String> = census_context
        .prepare("SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'shadow'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for (store_name, before, after) in [
        ("context", &context_before, &context_after),
        ("sessions", &sessions_before, &sessions_after),
    ] {
        let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        for table in names {
            let was = before.get(table).copied().unwrap_or_default();
            let now = after.get(table).copied().unwrap_or_default();
            let key = format!("{store_name}.{table}");
            let disposition = dispositions
                .get(&key)
                .map_or("not in the inventory", String::as_str);
            if was.chosen > 0 || now.chosen > 0 {
                deleted_rows.push(format!(
                    "{key} {} -> {} ({disposition})",
                    was.chosen, now.chosen
                ));
            }
            if was.other != now.other {
                let kind = if disposition == "own" {
                    "the retire's own record"
                } else if disposition == "cleared" {
                    "cleared by rule: the chat's copies there are removed or emptied"
                } else if store_name == "context" && shadows.contains(table) {
                    "full-text index structure, no chat's rows"
                } else {
                    outside.push(key.clone());
                    "outside the rules"
                };
                differing.push(format!(
                    "{key} {} -> {} ({disposition}; {kind})",
                    was.other, now.other
                ));
            }
        }
    }
    say(
        "3-rows",
        started,
        format!("chosen chats' rows per table, before -> after: {deleted_rows:?}"),
    );
    say(
        "3-rows",
        started,
        format!("other chats' rows that differ: {differing:?}"),
    );
    summary.push(format!(
        "step 3 rows of the chosen chats per table, before -> after: {deleted_rows:?}"
    ));
    summary.push(format!(
        "step 3 rows of all other chats, tables that differ: {differing:?}; outside the rules: {outside:?} (expected: [])"
    ));
    let found = |path: &Path| -> BTreeMap<String, usize> {
        let hits = scan_store(path, &needles);
        chosen
            .iter()
            .map(|chat| {
                let count = fragments
                    .iter()
                    .enumerate()
                    .filter(|(n, (s, _))| *s == chat.session && hits.contains(n))
                    .count();
                (chat.session.clone(), count)
            })
            .collect()
    };
    let after_delete = (found(&context), found(&sessions));
    let stored_after_delete = stored_left(&[context.as_path(), sessions.as_path()], &stored);
    {
        let conn = host.conn.lock().unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }
    checkpoint(&sessions);
    let after_checkpoint = (found(&context), found(&sessions));
    let stored_after_checkpoint = stored_left(&[context.as_path(), sessions.as_path()], &stored);
    for (when, lines) in [
        ("after the delete", &stored_after_delete),
        ("after a checkpoint", &stored_after_checkpoint),
    ] {
        for line in lines {
            let line = format!("{when}: {line}");
            say("3-stored", started, &line);
            summary.push(format!("step 3 stored form {line}"));
        }
    }
    // What each stored-form fragment still in a file after the checkpoint
    // is, and whether it counts as left.
    {
        let chat_ids: Vec<&str> = chosen.iter().map(|chat| chat.session.as_str()).collect();
        let (lines, left, text) = stored_leftovers(
            &[context.as_path(), sessions.as_path()],
            &stored,
            &stored_ids,
            &chat_ids,
        );
        for line in &lines {
            say("3-stored-left", started, line);
            summary.push(format!("step 3 stored form leftover {line}"));
        }
        let line = format!(
            "stored-form fragments left after a checkpoint: {left} of {} ({text} look like text; {} kept by design)",
            stored.len(),
            lines.len() - left
        );
        say("3-stored-left", started, &line);
        summary.push(format!("step 3 {line}"));
    }
    for chat in &chosen {
        let sampled = fragments.iter().filter(|(s, _)| *s == chat.session).count();
        let line = format!(
            "chat {}: {} bytes of message text before; of {sampled} sampled fragments still in the files after the delete: context.db {} sessions.db {}; after a checkpoint: context.db {} sessions.db {}",
            chat.session,
            text_bytes[&chat.session],
            after_delete.0[&chat.session],
            after_delete.1[&chat.session],
            after_checkpoint.0[&chat.session],
            after_checkpoint.1[&chat.session],
        );
        say("3-text", started, &line);
        summary.push(format!("step 3 {line}"));
    }
    // Where each fragment still in a file after the checkpoint is: in a live
    // row, or only in space no live row uses. Fragment numbers are their
    // order among the chat's samples; no text is printed.
    for (name, path) in [("context.db", &context), ("sessions.db", &sessions)] {
        let hits = scan_store(path, &needles);
        for chat in &chosen {
            let mine: Vec<usize> = fragments
                .iter()
                .enumerate()
                .filter(|(_, (s, _))| *s == chat.session)
                .map(|(n, _)| n)
                .collect();
            let left: BTreeSet<usize> = mine.iter().copied().filter(|n| hits.contains(n)).collect();
            if left.is_empty() {
                continue;
            }
            let places = where_left(path, &needles, &left, &[chat.session.as_str()]);
            for (n, where_found) in places {
                let number = mine.iter().position(|m| *m == n).unwrap_or(n) + 1;
                let line = format!(
                    "chat {}: fragment {number} in {name}: {}",
                    chat.session,
                    where_found.into_iter().collect::<Vec<_>>().join("; ")
                );
                say("3-text", started, &line);
                summary.push(format!("step 3 {line}"));
            }
        }
    }
    say(
        "3-index-cost",
        started,
        "indexing and deleting a probe chat to time the index; lock-hold lines printed from here on are the probe's delete, not a retired chat's",
    );
    drop(needles);
    drop(fragments);
    let after_wall = step.elapsed();
    let harness = chosen[0].harness.clone();
    let fenced_cost = {
        let mut conn = host.conn.lock().unwrap();
        index_cost(&mut conn, &harness)
    };
    summary.push(format!(
        "step 3 wall time: counting and sampling before {:.1}s, the delete {:.1}s, counting and file search after {:.1}s",
        before_wall.as_secs_f64(),
        delete_wall.as_secs_f64(),
        after_wall.as_secs_f64()
    ));

    // 4. Settle the fence as the next start would.
    let step = Instant::now();
    let fence = crate::context_db::ContextDb::open(&context)
        .unwrap()
        .settle_retire_fence()
        .unwrap();
    let settle_wall = step.elapsed();
    let settled_cost = {
        let mut conn = host.conn.lock().unwrap();
        index_cost(&mut conn, &harness)
    };
    let line = format!(
        "the next start's settle: {fence:?} in {:.1}s",
        settle_wall.as_secs_f64()
    );
    say("4-settle", started, &line);
    summary.push(format!("step 4 {line}"));
    summary.push(format!(
        "index write of another chat, per message: {:.1} µs while the fence stands, {:.1} µs after it is settled",
        fenced_cost.as_secs_f64() * 1e6,
        settled_cost.as_secs_f64() * 1e6
    ));
    drop(retire);
    drop(listed);
    drop(census_context);
    drop(census_sessions);
    drop(Arc::try_unwrap(host).ok());
    drop(store);
    checkpoint(&context);
    checkpoint(&sessions);
    let integrity = format!(
        "context.db: {}; sessions.db: {}",
        checks(&context),
        checks(&sessions)
    );
    say("4-checks", started, &integrity);
    summary.push(format!("checks {integrity}"));
    summary.push(format!(
        "file sizes (with sidecars, after a checkpoint): context.db {} -> {} bytes, sessions.db {} -> {} bytes",
        sizes_before.0,
        size_of(&context),
        sizes_before.1,
        size_of(&sessions)
    ));
    summary.push(format!(
        "total wall time {:.1}s",
        started.elapsed().as_secs_f64()
    ));
    println!("===== REHEARSAL SUMMARY BEGIN =====");
    for line in &summary {
        println!("{line}");
    }
    println!("===== REHEARSAL SUMMARY END =====");
}

/// A folder under `target/scratch/` for a guard test, removed after.
fn scratch_dir() -> tempfile::TempDir {
    std::fs::create_dir_all(scratch_root()).unwrap();
    tempfile::Builder::new()
        .prefix("rehearsal-guard-")
        .tempdir_in(scratch_root())
        .unwrap()
}

#[cfg(unix)]
#[test]
fn the_rehearsal_refuses_a_live_path_a_link_and_a_path_outside_target_scratch() {
    let dir = scratch_dir();
    let base = dir.path().canonicalize().unwrap();
    let scratch = base.join("scratch");
    let home = base.join("home");
    std::fs::create_dir_all(&scratch).unwrap();
    let write = |path: &Path| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"a store copy").unwrap();
        path.to_owned()
    };
    let refused = |path: &Path, scratch: &Path, why: &str| {
        let error = guarded_copy(&path.to_string_lossy(), scratch, &home).unwrap_err();
        assert!(error.contains(why), "{error}");
    };
    let copy = write(&scratch.join("context-copy.db"));
    assert_eq!(
        guarded_copy(&copy.to_string_lossy(), &scratch, &home).unwrap(),
        copy
    );
    // Not absolute.
    let error = guarded_copy("context-copy.db", &scratch, &home).unwrap_err();
    assert!(error.contains("not an absolute path"), "{error}");
    // Outside the scratch folder.
    refused(
        &write(&base.join("elsewhere/context-copy.db")),
        &scratch,
        "not under",
    );
    // Inside a live folder, even where the scratch rule alone would accept it.
    for live in [".local/share/cortexkit", ".config/cortexkit"] {
        let path = write(&home.join(live).join("magic-context/context.db"));
        refused(&path, &base, "live folder");
    }
    // A symbolic link to a copy.
    let link = scratch.join("link.db");
    std::os::unix::fs::symlink(&copy, &link).unwrap();
    refused(&link, &scratch, "symbolic link");
    // A path through a linked folder is not canonical.
    let folder = scratch.join("folder-link");
    std::os::unix::fs::symlink(&scratch, &folder).unwrap();
    refused(&folder.join("context-copy.db"), &scratch, "canonical");
    // A sidecar that is a link.
    let sided = write(&scratch.join("sided.db"));
    std::os::unix::fs::symlink(&copy, sidecar_of(&sided, "-wal")).unwrap();
    refused(&sided, &scratch, "symbolic link");
    // Not a file.
    refused(&scratch, &base, "not a regular file");
    // A hard link: both names are refused.
    let hard = scratch.join("hard.db");
    std::fs::hard_link(&copy, &hard).unwrap();
    refused(&hard, &scratch, "hard link");
    refused(&copy, &scratch, "hard link");
}

#[test]
fn the_rehearsal_refuses_a_chosen_chat_not_in_the_store() {
    let dir = scratch_dir();
    let conn = super::tests::fixture_tests::store(dir.path());
    assert!(super::tests::fixture_tests::seed_session(&conn, "ses_here", "pi", 2).is_empty());
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    super::tests::support_tests::keep_state(
        &store,
        &cortexkit_role_compaction::read::SessionRef::new("thalamus-pi", "pi", "ses_state_only"),
    );
    let chats = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(h, s)| ((*h).to_owned(), (*s).to_owned()))
            .collect()
    };
    check_chosen(
        &conn,
        &store,
        &chats(&[("pi", "ses_here"), ("pi", "ses_state_only")]),
    )
    .unwrap();
    let error = check_chosen(
        &conn,
        &store,
        &chats(&[("pi", "ses_here"), ("pi", "ses_absent")]),
    )
    .unwrap_err();
    assert!(
        error.contains("pi:ses_absent is not in either store"),
        "{error}"
    );
    // The list of chats: a session id may hold `:`; the harness may not be
    // missing.
    assert_eq!(
        parse_chats("pi:ses_1, opencode:alfonso:bg_2").unwrap(),
        chats(&[("pi", "ses_1"), ("opencode", "alfonso:bg_2")])
    );
    for wrong in ["ses_1", ":ses_1", "pi:", "", " , "] {
        assert!(parse_chats(wrong).is_err(), "{wrong}");
    }
    // The stand-in list's entries: opened, unopened by its ref, and opened
    // with another agent holding the id.
    assert_eq!(
        parse_entries("pi:ses_1,unopened:pi-session:r-7,held:agent-b/opencode:pi:ses_2").unwrap(),
        [
            Spec::Opened {
                harness: "pi".into(),
                session: "ses_1".into(),
                held_by: None
            },
            Spec::Unopened {
                ref_kind: "pi-session".into(),
                reference: "r-7".into()
            },
            Spec::Opened {
                harness: "pi".into(),
                session: "ses_2".into(),
                held_by: Some(("agent-b".into(), "opencode".into()))
            },
        ]
    );
    for wrong in [
        "unopened:r-7",
        "held:agent-b:pi:ses_2",
        "held:agent-b/opencode",
    ] {
        assert!(parse_entries(wrong).is_err(), "{wrong}");
    }
}

#[test]
fn rehearsal_census_counts_the_retired_chats_outgoing_hold() {
    let dir = scratch_dir();
    let mut conn = super::tests::fixture_tests::store(dir.path());
    let session = "ses_retired";
    let neighbor = "ses_retired_extra";
    let selected = Chosen {
        harness: "pi".into(),
        session: session.into(),
        why: "fixture".into(),
        entries: Vec::new(),
    };
    for (harness, chat) in [("pi", session), ("opencode2", session), ("pi", neighbor)] {
        conn.execute(
            "INSERT INTO schema_migrations_meta (key,value) VALUES (?1,?2)",
            rusqlite::params![
                crate::agent_data::outgoing::key(harness, chat),
                r#"{"version":1,"cut":"fixture"}"#
            ],
        )
        .unwrap();
    }
    mark_chosen(&conn, &BTreeSet::from([session.to_owned()]), &[selected]);
    let before = census(&conn, chosen_rows)["schema_migrations_meta"];
    assert_eq!(before.chosen, 2);

    let agent = "retired-agent";
    assert!(super::rows::begin_delete(&conn, session, agent, 1).unwrap());
    super::delete::delete_session(&mut conn, super::delete::Target { session, agent }).unwrap();
    let after = census(&conn, chosen_rows)["schema_migrations_meta"];
    assert_eq!(after.chosen, 0);
    assert_eq!(after.other, before.other);
}

/// Write a store pair to try the rehearsal on, into `MC_RETIRE_FIXTURE_DIR`
/// (a folder under `target/scratch/`): a version-113 `context.db` with the
/// historic leftover tables, chats with message text of their own, one chat
/// that only the context store holds, one that only `sessions.db` holds, and
/// one (`ses_shared`) held under two harnesses.
#[test]
#[ignore = "writes a fixture for the rehearsal; run by hand"]
fn make_rehearsal_fixture() {
    use super::tests::fixture_tests::{add_legacy_tables, seed_session, store, HARNESS};
    let dir = PathBuf::from(required("MC_RETIRE_FIXTURE_DIR"));
    std::fs::create_dir_all(&dir).unwrap();
    let conn = store(&dir);
    add_legacy_tables(&conn);
    let chats = [
        ("ses_big", 400),
        ("ses_small", 30),
        ("ses_context_only", 20),
        ("ses_other_1", 60),
        ("ses_other_2", 60),
        ("ses_shared", 10),
    ];
    for (session, messages) in chats {
        assert!(seed_session(&conn, session, HARNESS, 3).is_empty());
        for ordinal in 100..100 + messages {
            conn.execute(
                "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
                 VALUES (?1, ?2, ?3, 'user', 'a message of ' || ?1 || ': ' || hex(randomblob(60)))",
                rusqlite::params![session, ordinal, format!("m-{ordinal}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid)
                 VALUES (?1, ?2, last_insert_rowid())",
                rusqlite::params![session, ordinal],
            )
            .unwrap();
        }
    }
    // A chat id held under a second harness as well, as another agent's
    // chat of the same id would be.
    assert!(seed_session(&conn, "ses_shared", "opencode", 1).is_empty());
    drop(conn);
    crate::context_db::rollback_context_114(&dir.join("context.db")).unwrap();
    let sessions = Store::open(&dir.join("sessions.db")).unwrap();
    for session in [
        "ses_big",
        "ses_small",
        "ses_other_1",
        "ses_other_2",
        "ses_state_only",
        "ses_shared",
    ] {
        super::tests::support_tests::keep_state(
            &sessions,
            &cortexkit_role_compaction::read::SessionRef::new("thalamus-pi", HARNESS, session),
        );
    }
    super::tests::support_tests::keep_state(
        &sessions,
        &cortexkit_role_compaction::read::SessionRef::new(
            "thalamus-opencode",
            "opencode",
            "ses_shared",
        ),
    );
    drop(sessions);
    for name in ["context.db", "sessions.db"] {
        checkpoint(&dir.join(name));
    }
    println!("fixture written to {}", dir.display());
}

/// Fragments sampled from one value overlap (a value of 72 to 143 bytes
/// gives three fragments at a third, a half and two thirds of it). Each is
/// found in the value it came from: a search that resumed after each match
/// found only the first.
#[test]
fn r8_q8_overlapping_fragments_of_one_value() {
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let value: Vec<u8> = (0..110usize).map(|n| alphabet[(n * 7) % 36]).collect();
    let pieces = windows_of(&value);
    assert_eq!(pieces.len(), 3);
    let needles = Needles::of_bytes(pieces);
    let mut found = BTreeSet::new();
    needles.found_in(&value, &mut found);
    assert_eq!(found, BTreeSet::from([0, 1, 2]));
    // The same through the file scan.
    let dir = scratch_dir();
    let path = dir.path().join("value.bin");
    std::fs::write(&path, &value).unwrap();
    let mut in_file = BTreeSet::new();
    scan_file(&path, &needles, &mut in_file);
    assert_eq!(in_file, BTreeSet::from([0, 1, 2]));
}

/// A deleted row's id-like fragment left in dead space of a page, once with
/// a live row of no chat also holding the same bytes and once without. With
/// the live row it is kept by design, and the line says one further copy is
/// in the file beside the live row's; without it, it is left.
#[test]
fn r8_q8_dead_space_leftover_hidden_by_a_live_row_of_no_chat() {
    fn file_with(path: &Path, dead: &[u8], live_no_chat: Option<&[u8]>) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA secure_delete = 0;
             CREATE TABLE t (id INTEGER PRIMARY KEY, session_id TEXT, body BLOB);
             CREATE TABLE kv (key TEXT PRIMARY KEY, value BLOB);",
        )
        .unwrap();
        let mut body = b"start ".to_vec();
        body.extend_from_slice(dead);
        body.extend_from_slice(b" end of a long message body that is longer than the fragment");
        conn.execute(
            "INSERT INTO t (session_id, body) VALUES ('ses_retired', ?1)",
            [&body],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO t (session_id, body) VALUES ('ses_other', 'filler')",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM t WHERE session_id = 'ses_retired'", [])
            .unwrap();
        if let Some(live) = live_no_chat {
            conn.execute("INSERT INTO kv (key, value) VALUES ('later', ?1)", [live])
                .unwrap();
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let piece = b"ses_retired_q8x0y1z2w3v4".to_vec();
    assert_eq!(piece.len(), FRAGMENT);
    let samples = vec![(
        "context.message_history_fts_content.c4".to_owned(),
        piece.clone(),
    )];
    let ids: BTreeSet<Vec<u8>> = [b"ses_retired".to_vec()].into_iter().collect();
    let dir = scratch_dir();

    let with_live = dir.path().join("with-live-row.db");
    file_with(&with_live, &piece, Some(&piece));
    assert_eq!(file_copies(&with_live, &piece), 2);
    assert_eq!(live_copies(&with_live, &piece), 1);
    let (lines, left, text) =
        stored_leftovers(&[with_live.as_path()], &samples, &ids, &["ses_retired"]);
    assert_eq!((left, text), (0, 0), "{lines:?}");
    assert!(
        lines[0].contains("kept by design: kv.value; 1 further copies"),
        "{lines:?}"
    );

    let dead_only = dir.path().join("dead-space-only.db");
    file_with(&dead_only, &piece, None);
    let (lines, left, _) =
        stored_leftovers(&[dead_only.as_path()], &samples, &ids, &["ses_retired"]);
    assert_eq!(left, 1, "{lines:?}");
    assert!(lines[0].ends_with("; left"), "{lines:?}");
}
