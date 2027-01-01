//! The module's own migrations of `mc.db`.
//!
//! Up to version 105 the standalone plugin owned the schema (its
//! `migrations.ts`). The module store builds on that schema and applies its
//! own migrations starting at 106. Serving never runs the catch-up for old
//! plugin data: that code is kept for import and exercised by its own tests.
//!
//! Each migration runs in its own `BEGIN IMMEDIATE` transaction and records
//! itself in `schema_migrations`, the table the plugin's migrations use, so
//! the version check in [`crate::context_db`] reads one history.

use std::path::Path;

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};

pub use crate::context_db::{live_schema_version, CONTEXT_BUSY_TIMEOUT};
use crate::memory_writes::normalized_hash;

#[path = "context_migrations_118.rs"]
pub mod agent_replica_118;
#[path = "context_migrations_125.rs"]
pub mod app_move_125;
#[path = "context_migrations_124.rs"]
pub mod attempt_indexes_124;
#[path = "context_catch_up.rs"]
mod catch_up;
#[path = "context_migrations_117.rs"]
pub mod cjk_117;
#[path = "import/tables.rs"]
mod import_tables;
#[path = "context_migrations_122.rs"]
pub mod moved_numbers_122;
#[path = "context_migrations_119.rs"]
pub(crate) mod removal_119;
#[path = "context_migrations_120.rs"]
pub mod removal_120;
#[path = "replica/schema.rs"]
pub mod replica_schema;
#[path = "context_migrations_127.rs"]
pub(crate) mod shared_memories_127;
#[path = "context_migrations_126.rs"]
mod side_chat_releases_126;
#[cfg(any(test, feature = "test-support"))]
pub use shared_memories_127::rewind_127_for_tests;
#[cfg(any(test, feature = "test-support"))]
pub fn rewind_126_for_tests(path: &Path) {
    rewind_127_for_tests(path);
    side_chat_releases_126::rewind_126_for_tests(path);
}
#[path = "context_migrations_121.rs"]
pub mod storage_names_121;
#[path = "context_migrations_123.rs"]
pub mod summary_search_123;
#[path = "context_migrations_128.rs"]
pub mod summary_words_128;

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_117_tests.rs"]
pub mod cjk_117_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "context_catch_up_tests.rs"]
pub mod catch_up_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_keeper_tests.rs"]
pub mod keeper_tests;

/// The last schema version the plugin's migrations produced.
pub const PLUGIN_SCHEMA_VERSION: u32 = crate::context_db::PLUGIN_SCHEMA_VERSION;
pub use catch_up::RELEASED_PLUGIN_VERSION as OLDEST_PLUGIN_SCHEMA;

/// First migration that distinguishes the old module store from a plugin store.
pub(crate) const FIRST_MODULE_VERSION: u32 = 106;

/// The schema version this build reads and writes.
pub const SCHEMA_VERSION: u32 = summary_words_128::VERSION as u32;

use crate::schema_compat::{self, Step};

const HISTORY_STRETCHES_VERSION: i64 = 113;
const SESSION_AGENT_VERSION: i64 = 114;
const IMPORT_BOOKKEEPING_VERSION: i64 = 115;
pub const KEEPER_VERSION: i64 = 116;
const IMPORT_TABLES_115: [&str; 4] = [
    "mc_import_decisions",
    "mc_import_origins",
    "mc_import_records",
    "mc_import_replies",
];
// Children precede their parents so the downgrade also works with foreign keys on.
pub const KEEPER_TABLES: [&str; 12] = [
    "keeper_list_item_memories",
    "keeper_list_items",
    "keeper_daily_lists",
    "keeper_daily_slots",
    "keeper_daily_slot_counts",
    "keeper_proposals",
    "keeper_receipts",
    "keeper_verdicts",
    "keeper_session_memories",
    "keeper_sessions",
    "keeper_passes",
    "keeper_memory_state",
];

struct Migration {
    step: Step,
    description: &'static str,
    /// The migration rebuilds a table that other tables reference with
    /// `ON DELETE CASCADE`. Foreign keys are switched off around it, because
    /// dropping the old table would otherwise delete the referencing rows.
    /// The pragma can't change inside a transaction, so it is set outside.
    rebuilds_referenced_table: bool,
    up: fn(&Transaction) -> rusqlite::Result<()>,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        step: Step::needed(FIRST_MODULE_VERSION),
        description: "memory levels, owners and profile categories",
        rebuilds_referenced_table: true,
        up: memory_levels_106,
    },
    Migration {
        step: Step::needed(107),
        description: "the module's dreamer schedules, locks and runs",
        rebuilds_referenced_table: false,
        up: dreamer_107,
    },
    Migration {
        step: Step::needed(108),
        description: "indexed git commits keyed by project and sha",
        rebuilds_referenced_table: true,
        up: git_commits_per_project_108,
    },
    Migration {
        step: Step::needed(109),
        description: "the git line each memory was learned on",
        rebuilds_referenced_table: false,
        up: memory_lines_109,
    },
    Migration {
        step: Step::needed(110),
        description: "the docs-upkeep task's proposals",
        rebuilds_referenced_table: false,
        up: docs_proposals_110,
    },
    Migration {
        step: Step::needed(111),
        description: "attribution facts for the child sessions ck-mc starts",
        rebuilds_referenced_table: false,
        up: attribution_facts_111,
    },
    Migration {
        step: Step::needed(112),
        description: "memories shared across the user's computers; the Engram memory sync's tables dropped; message search rows found by full-text row",
        rebuilds_referenced_table: false,
        up: shared_memories_112,
    },
    Migration {
        step: Step::needed(HISTORY_STRETCHES_VERSION as u32),
        description: "stretch texts for older session history",
        rebuilds_referenced_table: false,
        up: history_stretches_113,
    },
    Migration {
        step: Step::needed(SESSION_AGENT_VERSION as u32),
        description: "which agent each session belongs to",
        rebuilds_referenced_table: false,
        up: session_agent_114,
    },
    Migration {
        step: Step::needed(IMPORT_BOOKKEEPING_VERSION as u32),
        description: "local legacy import bookkeeping",
        rebuilds_referenced_table: false,
        up: import_tables::create,
    },
    Migration {
        step: Step::needed(KEEPER_VERSION as u32),
        description: "local memory keeper state",
        rebuilds_referenced_table: false,
        up: keeper_116,
    },
    Migration {
        step: Step::needed(cjk_117::VERSION as u32),
        description: "CJK token boundaries in word search",
        rebuilds_referenced_table: false,
        up: cjk_117::upgrade,
    },
    Migration {
        step: Step::needed(agent_replica_118::VERSION as u32),
        description: "capture agent-owned memories for sharing",
        rebuilds_referenced_table: false,
        up: agent_replica_118::upgrade,
    },
    Migration {
        step: Step::needed(removal_119::VERSION as u32),
        description: "local project removal reviews with fixed expiry",
        rebuilds_referenced_table: false,
        up: removal_119::upgrade,
    },
    Migration {
        step: Step::needed(removal_120::VERSION as u32),
        description: "local progress for verified project removals",
        rebuilds_referenced_table: false,
        up: removal_120::upgrade,
    },
    Migration {
        step: Step::needed(storage_names_121::VERSION as u32),
        description: "the name each chat's message index is stored under",
        rebuilds_referenced_table: false,
        up: storage_names_121::upgrade,
    },
    Migration {
        step: Step::needed(moved_numbers_122::VERSION as u32),
        description: "what memory and note numbers meant to a chat before it moved here",
        rebuilds_referenced_table: false,
        up: moved_numbers_122::upgrade,
    },
    Migration {
        step: Step::needed(summary_search_123::VERSION as u32),
        description: "word search over history summaries",
        rebuilds_referenced_table: false,
        up: summary_search_123::upgrade,
    },
    Migration {
        step: Step::needed(attempt_indexes_124::VERSION as u32),
        description: "summarizer attempts found by their chat",
        rebuilds_referenced_table: false,
        up: attempt_indexes_124::upgrade,
    },
    Migration {
        step: Step::harmless(
            app_move_125::VERSION as u32,
            "Two tables and two nullable columns that stay empty until a move of an old \
             store starts. That start raises the mark, because older programs cannot \
             keep the move's ledger when they delete a chat or a project.",
        ),
        description: "local offline app moves",
        rebuilds_referenced_table: false,
        up: app_move_125::upgrade,
    },
    Migration {
        step: Step::harmless(
            side_chat_releases_126::VERSION as u32,
            "The release queue and nullable local attribution fence are ignored by older \
             programs, which name their attribution columns and leave queued work in place.",
        ),
        description: "pending releases of Magic Context side chats",
        rebuilds_referenced_table: false,
        up: side_chat_releases_126::upgrade,
    },
    Migration {
        step: Step::harmless(
            shared_memories_127::VERSION as u32,
            "The sharing tables have no triggers or foreign keys to older tables. Older \
             programs ignore them and can still use their own tables.",
        ),
        description: "small hub shared memory store",
        rebuilds_referenced_table: false,
        up: shared_memories_127::upgrade,
    },
    Migration {
        step: Step::harmless(
            summary_words_128::VERSION as u32,
            "The summary word index is maintained by store triggers. Older queries can miss \
             words filed under former names, but summaries and their meaning search still work. \
             As with any ahead-usable store, an older build refuses to archive or move a chat \
             to another computer until the store and build versions match; no data is lost.",
        ),
        description: "summary word postings stay under their original chat name",
        rebuilds_referenced_table: false,
        up: summary_words_128::upgrade,
    },
];

/// Highest step a program must know to serve the current context store.
pub fn store_needed_version() -> u32 {
    MIGRATIONS
        .iter()
        .rev()
        .find(|migration| migration.step.harmless.is_none())
        .map_or(PLUGIN_SCHEMA_VERSION, |migration| migration.step.version)
}

/// Verify that the offline downgrade to schema 115 can run without dropping
/// keeper records, unless `give_up_keeper` explicitly permits that loss.
pub fn check_rollback_context_116(path: &Path, give_up_keeper: bool) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback_116(&tx, give_up_keeper)
}

/// Downgrade to schema 115. Stop every program using the store first. The
/// downgrade drops local keeper records, not changes already made to memories.
pub fn rollback_context_116(path: &Path, give_up_keeper: bool) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback_116(&tx, give_up_keeper)?;
    tx.execute_batch("DROP TRIGGER memories_keeper_purge; DROP TRIGGER memories_keeper_supersede;")
        .map_err(|error| error.to_string())?;
    // Dropping the keeper tables also drops their indexes and triggers.
    for table in KEEPER_TABLES {
        tx.execute_batch(&format!("DROP TABLE {table}"))
            .map_err(|error| error.to_string())?;
    }
    let removed = tx
        .execute(
            "DELETE FROM schema_migrations WHERE version = ?1",
            [KEEPER_VERSION],
        )
        .map_err(|error| error.to_string())?;
    if removed != 1 {
        return Err("could not remove schema migration 116".into());
    }
    tx.commit().map_err(|error| error.to_string())
}

fn check_rollback_116(conn: &Connection, give_up_keeper: bool) -> Result<(), String> {
    let check = |sql: &str, value: &dyn rusqlite::ToSql| -> Result<bool, String> {
        conn.query_row(sql, [value], |row| row.get(0))
            .map_err(|error| error.to_string())
    };
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != KEEPER_VERSION {
        return Err(format!("expected schema version 116, found {found}"));
    }
    if !check(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
        &IMPORT_BOOKKEEPING_VERSION,
    )? {
        return Err("schema migration 115 is missing".into());
    }
    if !check(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type = 'trigger' AND name = ?1)",
        &"memories_keeper_purge",
    )? {
        return Err("memories_keeper_purge is missing".into());
    }
    for table in KEEPER_TABLES {
        if !check(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type = 'table' AND name = ?1)",
            &table,
        )? {
            return Err(format!("{table} is missing"));
        }
        if !give_up_keeper
            && conn
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table})"),
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|error| error.to_string())?
        {
            return Err("rolling back loses local keeper state, including pending verdicts, proposals and lists; changes already made to memories stay. Pass --give-up-keeper to roll back anyway".into());
        }
    }
    Ok(())
}

/// Check whether the offline rollback from schema 115 to 114 can run.
pub fn check_rollback_context_115(path: &Path) -> Result<(), String> {
    check_rollback_context_115_with(path, false)
}

/// [`check_rollback_context_115`]; `give_up_imports` accepts losing import receipts.
pub fn check_rollback_context_115_with(path: &Path, give_up_imports: bool) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback_115(&tx, give_up_imports)
}

/// Downgrade an existing store from schema 115 to 114. Stop every program using
/// the store first. Imported chats, memories and summaries stay in the store.
pub fn rollback_context_115(path: &Path) -> Result<(), String> {
    rollback_context_115_with(path, false)
}

/// [`rollback_context_115`]; `give_up_imports` accepts losing the receipts that
/// let a later build rerun an import without duplicating work and replay its reply.
/// A record not marked `done` blocks the rollback even with this option.
pub fn rollback_context_115_with(path: &Path, give_up_imports: bool) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback_115(&tx, give_up_imports)?;
    // SQLite drops a table's indexes with it.
    for table in IMPORT_TABLES_115 {
        tx.execute_batch(&format!("DROP TABLE {table}"))
            .map_err(|error| error.to_string())?;
    }
    let removed = tx
        .execute(
            "DELETE FROM schema_migrations WHERE version = ?1",
            [IMPORT_BOOKKEEPING_VERSION],
        )
        .map_err(|error| error.to_string())?;
    if removed != 1 {
        return Err("could not remove schema migration 115".into());
    }
    tx.commit().map_err(|error| error.to_string())
}

fn check_rollback_115(conn: &Connection, give_up_imports: bool) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != IMPORT_BOOKKEEPING_VERSION {
        return Err(format!("expected schema version 115, found {found}"));
    }
    let has_predecessor: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [SESSION_AGENT_VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_predecessor {
        return Err("schema migration 114 is missing".into());
    }
    for table in IMPORT_TABLES_115 {
        let has_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if !has_table {
            return Err(format!("{table} is missing"));
        }
    }
    let unfinished = conn
        .prepare(
            "SELECT source_harness, source_session, state FROM mc_import_records
             WHERE state <> 'done' ORDER BY source_harness, source_session",
        )
        .and_then(|mut stmt| {
            stmt.query_map([], |row| {
                let harness: String = row.get(0)?;
                let session: String = row.get(1)?;
                let state: String = row.get(2)?;
                Ok(format!("{harness:?}/{session:?} ({state})"))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    if !unfinished.is_empty() {
        return Err(format!(
            "unfinished imports: {}; finish them or clear them through their own retry before rolling back",
            unfinished.join(", ")
        ));
    }
    if !give_up_imports {
        for table in IMPORT_TABLES_115 {
            let has_rows: bool = conn
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table})"),
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if has_rows {
                return Err("rolling back loses the receipts that make import reruns idempotent and replay their replies. Imported chats, memories and summaries stay. Pass --give-up-imports to roll back anyway".into());
            }
        }
    }
    Ok(())
}

/// Check whether the offline rollback from schema 114 to 113 can run.
pub fn check_rollback_context_114(path: &Path) -> Result<(), String> {
    check_rollback_context_114_with(path, false)
}

/// [`check_rollback_context_114`]; `give_up_deleted` accepts losing the
/// record of chats a retire deleted.
pub fn check_rollback_context_114_with(path: &Path, give_up_deleted: bool) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback_114(&tx, give_up_deleted)
}

/// Downgrade an existing store from schema 114 to 113, returning the number
/// of `session_agent` rows dropped. Everything the retire feature wrote to
/// the store goes: its tables ([`retire_114::TABLES`]) with their indexes, the fence triggers on the chat
/// tables when a delete left them, and its records in
/// `schema_migrations_meta` (saved scrub ids). A 113 build reads none of
/// them, and a later 114 build starts the feature afresh. Every program
/// using the store must be stopped.
///
/// It refuses while a chat is being deleted: rolling back would drop the
/// fence and the only record a later start finishes the delete from. With
/// deleted chats on record it also refuses, unless `give_up_deleted` says
/// that record may go ([`rollback_context_114_with`]): without it a deleted
/// chat id could be started again on this computer.
pub fn rollback_context_114(path: &Path) -> Result<i64, String> {
    rollback_context_114_with(path, false)
}

/// [`rollback_context_114`]; `give_up_deleted` accepts losing the record of
/// chats a retire deleted.
pub fn rollback_context_114_with(path: &Path, give_up_deleted: bool) -> Result<i64, String> {
    // A serving ck-mc would go on using the tables this drops.
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback_114(&tx, give_up_deleted)?;
    let rows = tx
        .query_row("SELECT count(*) FROM session_agent", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    for trigger in retire_114::triggers() {
        tx.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{trigger}\""))
            .map_err(|error| error.to_string())?;
    }
    for table in retire_114::TABLES {
        tx.execute_batch(&format!("DROP TABLE {table}"))
            .map_err(|error| error.to_string())?;
    }
    tx.execute(
        "DELETE FROM schema_migrations_meta WHERE key LIKE 'retire\\_%' ESCAPE '\\'",
        [],
    )
    .map_err(|error| error.to_string())?;
    let removed = tx
        .execute(
            "DELETE FROM schema_migrations WHERE version = ?1",
            [SESSION_AGENT_VERSION],
        )
        .map_err(|error| error.to_string())?;
    if removed != 1 {
        return Err("could not remove schema migration 114".into());
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(rows)
}

fn check_rollback_114(conn: &Connection, give_up_deleted: bool) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != SESSION_AGENT_VERSION {
        return Err(format!("expected schema version 114, found {found}"));
    }
    for table in retire_114::TABLES {
        let has_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                                WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if !has_table {
            return Err(format!("{table} is missing"));
        }
    }
    let count = |state: &str| -> Result<i64, String> {
        conn.query_row(
            "SELECT count(*) FROM retire_chats WHERE state = ?1",
            [state],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())
    };
    let deleting = count("deleting")?;
    if deleting > 0 {
        return Err(format!(
            "{deleting} chat(s) of a retired agent are being deleted; start this build so it finishes the delete, then roll back"
        ));
    }
    let deleted = count("deleted")?;
    if deleted > 0 && !give_up_deleted {
        return Err(format!(
            "{deleted} chat(s) of a retired agent were deleted on this computer; rolling back loses that record, and a deleted chat id could then be started again here. Pass --give-up-deleted-record to roll back anyway"
        ));
    }
    let parked = count("parked")?;
    if parked > 0 && !give_up_deleted {
        return Err(format!(
            "{parked} chat(s) of a retired agent have a delete that was parked after failing at three starts, and part of their data may remain; rolling back loses the record that keeps them closed. Pass --give-up-deleted-record to roll back anyway"
        ));
    }
    Ok(())
}

/// Check whether the offline rollback from schema 113 to 112 can run.
pub fn check_rollback_context_113(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback_113(&tx)
}

/// Downgrade an existing store from schema 113 to 112, returning the number
/// of stretch rows dropped. Every program using the store must be stopped.
pub fn rollback_context_113(path: &Path) -> Result<i64, String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback_113(&tx)?;
    let rows = tx
        .query_row("SELECT count(*) FROM history_stretches", [], |row| {
            row.get(0)
        })
        .map_err(|error| error.to_string())?;
    tx.execute("DROP TABLE history_stretches", [])
        .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM context_store_meta WHERE key = 'stretch_prompt_epoch'",
        [],
    )
    .map_err(|error| error.to_string())?;
    let removed = tx
        .execute(
            "DELETE FROM schema_migrations WHERE version = ?1",
            [HISTORY_STRETCHES_VERSION],
        )
        .map_err(|error| error.to_string())?;
    if removed != 1 {
        return Err("could not remove schema migration 113".into());
    }
    tx.commit().map_err(|error| error.to_string())?;
    Ok(rows)
}

fn open_rollback_store(path: &Path, mode: OpenFlags) -> Result<Connection, String> {
    let path = path.canonicalize().map_err(|error| error.to_string())?;
    if !path.is_file() {
        return Err("expected an existing database file".into());
    }
    // An operator may pass the old filename to --db. Classify it before a
    // writable open, since SQLite can checkpoint a WAL when that handle closes.
    if mode.contains(OpenFlags::SQLITE_OPEN_READ_WRITE)
        && path.file_name() == Some(crate::storage_paths::PREVIOUS_CONTEXT_DB.as_ref())
        && crate::context_db::read_version(&path).map_err(|error| error.to_string())?
            < i64::from(FIRST_MODULE_VERSION)
    {
        return Err(
            "context.db belongs to the standalone plugin; select the module's mc.db".into(),
        );
    }
    let conn = crate::sqlite_checkpoint::open_context(
        path.as_path(),
        mode | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)
        .map_err(|error| error.to_string())?;
    Ok(conn)
}

fn check_rollback_113(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != HISTORY_STRETCHES_VERSION {
        return Err(format!("expected schema version 113, found {found}"));
    }
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                            WHERE type = 'table' AND name = 'history_stretches')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_table {
        return Err("history_stretches is missing".into());
    }
    Ok(())
}

/// Apply every pending migration to a store at `found`. Returns the version
/// the store is at afterwards. A store below the fresh schema or
/// above [`SCHEMA_VERSION`] is refused untouched.
pub fn upgrade(connection: &mut Connection, found: i64) -> Result<i64, String> {
    upgrade_reporting(connection, found, &|_| ()).map_err(|error| error.to_string())
}

pub(crate) fn upgrade_reporting(
    connection: &mut Connection,
    found: i64,
    progress: &dyn Fn(u32),
) -> Result<i64, crate::startup_error::StartupError> {
    upgrade_through_reporting(connection, found, SCHEMA_VERSION, progress)
}

/// The legacy catch-up is allowed only on the import op's private backup.
/// Normal module opens still go straight to `upgrade` and refuse these versions.
/// The migrations' log lines are about mc.db, so the whole upgrade of a backup
/// gets one line of its own instead.
pub fn upgrade_snapshot(connection: &mut Connection, found: i64) -> Result<i64, String> {
    let mut from = found;
    if (OLDEST_PLUGIN_SCHEMA..i64::from(PLUGIN_SCHEMA_VERSION)).contains(&found) {
        catch_up::catch_up(connection, found, now_ms())?;
        from = i64::from(PLUGIN_SCHEMA_VERSION);
    }
    let version =
        migrate(connection, from, SCHEMA_VERSION, |_| ()).map_err(|error| error.to_string())?;
    tracing::info!(
        from = found,
        to = version,
        "ck-mc: upgraded the import copy of the old store"
    );
    Ok(version)
}

/// [`upgrade`], stopping after migration `last`. A test brings a store to an
/// earlier version this way, fills it through that version's writers, and
/// then applies the next migration to rows as they really were.
#[cfg(any(test, feature = "test-support"))]
pub fn upgrade_through(connection: &mut Connection, found: i64, last: u32) -> Result<i64, String> {
    upgrade_through_reporting(connection, found, last, &|_| ()).map_err(|error| error.to_string())
}

fn upgrade_through_reporting(
    connection: &mut Connection,
    found: i64,
    last: u32,
    progress: &dyn Fn(u32),
) -> Result<i64, crate::startup_error::StartupError> {
    migrate(connection, found, last, |migration| {
        tracing::info!(
            version = %migration.step.version,
            migration = %migration.description,
            "ck-mc: mc.db migrated to a new schema version"
        );
        progress(migration.step.version);
    })
}

/// Apply the migrations after `found` through `last`, telling `applied` about
/// each one.
fn migrate(
    connection: &mut Connection,
    found: i64,
    last: u32,
    applied: impl Fn(&Migration),
) -> Result<i64, crate::startup_error::StartupError> {
    if found == i64::from(SCHEMA_VERSION) {
        return Ok(found);
    }
    if found < i64::from(PLUGIN_SCHEMA_VERSION) {
        return Err(format!(
            "schema version {found} is older than the base schema ({PLUGIN_SCHEMA_VERSION}) of mc.db"
        ).into());
    }
    if found > i64::from(SCHEMA_VERSION) {
        return Err(
            format!("schema version {found}; this ck-mc reads version {SCHEMA_VERSION}").into(),
        );
    }
    let mut at = found;
    for migration in MIGRATIONS.iter().filter(|migration| {
        i64::from(migration.step.version) > found && migration.step.version <= last
    }) {
        apply(connection, migration).map_err(|error| {
            crate::startup_error::StoreFile::Context.sqlite(error, |error| {
                format!("migration {}: {error}", migration.step.version)
            })
        })?;
        applied(migration);
        at = i64::from(migration.step.version);
    }
    Ok(at)
}

fn apply(connection: &mut Connection, migration: &Migration) -> rusqlite::Result<()> {
    let foreign_keys: bool = connection.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    if migration.rebuilds_referenced_table && foreign_keys {
        connection.execute_batch("PRAGMA foreign_keys=OFF")?;
    }
    let outcome = (|| {
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another process may have applied it while this one waited for the lock.
        let done: Option<i64> = tx
            .query_row(
                "SELECT version FROM schema_migrations WHERE version = ?1",
                [migration.step.version],
                |row| row.get(0),
            )
            .optional()?;
        if done.is_some() {
            return tx.commit();
        }
        (migration.up)(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, ?2, ?3)",
            params![migration.step.version, migration.description, now_ms()],
        )?;
        if migration.step.version >= attempt_indexes_124::VERSION as u32
            && migration.step.harmless.is_none()
        {
            schema_compat::record_needed(&tx, schema_compat::CONTEXT, migration.step.version)?;
        }
        tx.commit()
    })();
    let reset = if migration.rebuilds_referenced_table && foreign_keys {
        connection.execute_batch("PRAGMA foreign_keys=ON")
    } else {
        Ok(())
    };
    outcome.and(reset)
}

fn keeper_116(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE keeper_memory_state (
            memory_id INTEGER PRIMARY KEY,
            project_id TEXT NOT NULL,
            next_look_date TEXT NOT NULL,
            interval_days INTEGER NOT NULL CHECK (interval_days > 0),
            last_verdict TEXT,
            last_confidence INTEGER CHECK (last_confidence BETWEEN 0 AND 100),
            last_revision INTEGER,
            too_large_revision INTEGER,
            watched_files_json TEXT NOT NULL DEFAULT '[]'
         );
         CREATE INDEX keeper_state_by_project ON keeper_memory_state(project_id, next_look_date);

         CREATE TABLE keeper_passes (
            run_id TEXT PRIMARY KEY NOT NULL,
            project_id TEXT NOT NULL,
            pass_date TEXT NOT NULL,
            project_folder TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'finalized', 'closed'))
         );
         CREATE INDEX keeper_passes_by_project ON keeper_passes(project_id, pass_date);

         CREATE TABLE keeper_sessions (
            run_id TEXT NOT NULL REFERENCES keeper_passes(run_id),
            session_index INTEGER NOT NULL CHECK (session_index >= 0),
            status TEXT NOT NULL DEFAULT 'planned'
                CHECK (status IN ('planned', 'started', 'finalized', 'closed')),
            deadline_at_ms INTEGER,
            shown_lines_json TEXT NOT NULL DEFAULT '[]',
            facts_json TEXT NOT NULL DEFAULT '[]',
            missing_vector_count INTEGER NOT NULL DEFAULT 0 CHECK (missing_vector_count >= 0),
            PRIMARY KEY (run_id, session_index)
         );
         CREATE TABLE keeper_session_memories (
            run_id TEXT NOT NULL,
            session_index INTEGER NOT NULL,
            memory_id INTEGER NOT NULL,
            position INTEGER CHECK (position >= 0),
            reserved INTEGER NOT NULL DEFAULT 0 CHECK (reserved IN (0, 1)),
            shown INTEGER NOT NULL DEFAULT 0 CHECK (shown IN (0, 1)),
            revision INTEGER,
            conflicting INTEGER NOT NULL DEFAULT 0 CHECK (conflicting IN (0, 1)),
            CHECK (reserved = 0 OR (position IS NOT NULL AND shown = 0)),
            CHECK (shown = 0 OR (position IS NOT NULL AND revision IS NOT NULL)),
            CHECK (conflicting = 0 OR revision IS NOT NULL),
            PRIMARY KEY (run_id, session_index, memory_id),
            UNIQUE (run_id, session_index, position),
            FOREIGN KEY (run_id, session_index) REFERENCES keeper_sessions(run_id, session_index)
         );
         CREATE INDEX keeper_session_memories_by_memory ON keeper_session_memories(memory_id);

         CREATE TABLE keeper_verdicts (
            run_id TEXT NOT NULL,
            session_index INTEGER NOT NULL,
            memory_id INTEGER NOT NULL,
            survivor_id INTEGER,
            verdict_json TEXT NOT NULL,
            route_json TEXT NOT NULL,
            watched_files_json TEXT NOT NULL DEFAULT '[]',
            PRIMARY KEY (run_id, session_index, memory_id),
            FOREIGN KEY (run_id, session_index, memory_id)
                REFERENCES keeper_session_memories(run_id, session_index, memory_id)
         );
         CREATE INDEX keeper_verdicts_by_memory ON keeper_verdicts(memory_id);
         CREATE INDEX keeper_verdicts_by_survivor ON keeper_verdicts(survivor_id);
         CREATE TABLE keeper_receipts (
            run_id TEXT NOT NULL,
            session_index INTEGER NOT NULL,
            memory_id INTEGER NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('applied', 'proposed', 'refused')),
            PRIMARY KEY (run_id, session_index, memory_id),
            FOREIGN KEY (run_id, session_index, memory_id)
                REFERENCES keeper_session_memories(run_id, session_index, memory_id)
         );
         CREATE INDEX keeper_receipts_by_memory ON keeper_receipts(memory_id);

         CREATE TABLE keeper_proposals (
            proposal_id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL,
            memory_id INTEGER NOT NULL,
            memory_revision INTEGER NOT NULL,
            survivor_id INTEGER,
            survivor_revision INTEGER,
            verdict_kind TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            evidence_json TEXT NOT NULL,
            watched_files_json TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT 'open'
                CHECK (status IN ('open', 'accepted', 'declined', 'superseded')),
            last_listed_date TEXT,
            CHECK ((survivor_id IS NULL) = (survivor_revision IS NULL))
         );
         CREATE UNIQUE INDEX keeper_one_open_proposal ON keeper_proposals(memory_id)
            WHERE status = 'open';
         CREATE INDEX keeper_proposals_by_project ON keeper_proposals(project_id, status, last_listed_date);
         CREATE INDEX keeper_proposals_by_memory ON keeper_proposals(memory_id);
         CREATE INDEX keeper_proposals_by_survivor ON keeper_proposals(survivor_id);
         CREATE TRIGGER memories_keeper_supersede AFTER UPDATE OF revision, status ON memories
         WHEN OLD.revision IS NOT NEW.revision OR OLD.status IS NOT NEW.status BEGIN
            UPDATE keeper_memory_state SET last_revision = 0 WHERE memory_id IN (
                SELECT memory_id FROM keeper_proposals
                 WHERE status = 'open' AND (memory_id = NEW.id OR survivor_id = NEW.id)
            );
            UPDATE keeper_proposals SET status = 'superseded'
             WHERE status = 'open' AND (memory_id = NEW.id OR survivor_id = NEW.id);
         END;
         CREATE TABLE keeper_daily_slot_counts (
            project_id TEXT NOT NULL,
            pass_date TEXT NOT NULL,
            charged_count INTEGER NOT NULL CHECK (charged_count BETWEEN 1 AND 240),
            PRIMARY KEY (project_id, pass_date)
         );
         CREATE TABLE keeper_daily_slots (
            project_id TEXT NOT NULL,
            pass_date TEXT NOT NULL,
            memory_id INTEGER NOT NULL,
            PRIMARY KEY (project_id, pass_date, memory_id)
         );
         CREATE INDEX keeper_daily_slots_by_memory ON keeper_daily_slots(memory_id);
         CREATE TRIGGER keeper_count_slot AFTER INSERT ON keeper_daily_slots BEGIN
            SELECT RAISE(ABORT, 'keeper daily slot limit reached') WHERE EXISTS (
                SELECT 1 FROM keeper_daily_slot_counts
                 WHERE project_id = NEW.project_id AND pass_date = NEW.pass_date AND charged_count = 240
            );
            INSERT INTO keeper_daily_slot_counts (project_id, pass_date, charged_count)
                VALUES (NEW.project_id, NEW.pass_date, 1)
                ON CONFLICT (project_id, pass_date) DO UPDATE SET charged_count = charged_count + 1;
         END;",
    )?;
    keeper_lists_116(tx)
}

fn keeper_lists_116(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE keeper_daily_lists (
            project_id TEXT NOT NULL,
            list_date TEXT NOT NULL,
            sealed INTEGER NOT NULL DEFAULT 0 CHECK (sealed IN (0, 1)),
            body TEXT,
            body_digest TEXT,
            publication_state TEXT CHECK (publication_state IN ('pending', 'published', 'removed')),
            CHECK (sealed = 1 OR publication_state IS NULL),
            CHECK ((body IS NOT NULL) = (publication_state IS 'pending' OR publication_state IS 'published')),
            CHECK ((body IS NULL) = (body_digest IS NULL)),
            PRIMARY KEY (project_id, list_date)
         );
         CREATE TABLE keeper_list_items (
            item_id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL,
            pass_date TEXT NOT NULL,
            list_date TEXT,
            kind TEXT NOT NULL CHECK (kind IN ('proposal', 'change', 'undecided')),
            payload_json TEXT NOT NULL,
            FOREIGN KEY (project_id, list_date) REFERENCES keeper_daily_lists(project_id, list_date)
         );
         CREATE INDEX keeper_list_items_by_project ON keeper_list_items(project_id, list_date, item_id);
         CREATE TABLE keeper_list_item_memories (
            item_id INTEGER NOT NULL REFERENCES keeper_list_items(item_id) ON DELETE CASCADE,
            memory_id INTEGER NOT NULL,
            PRIMARY KEY (item_id, memory_id)
         );
         CREATE INDEX keeper_list_members_by_memory ON keeper_list_item_memories(memory_id);
         CREATE TRIGGER keeper_purge_list_members AFTER DELETE ON keeper_list_items BEGIN
            DELETE FROM keeper_list_item_memories WHERE item_id = OLD.item_id;
         END;

         CREATE TRIGGER memories_keeper_purge AFTER DELETE ON memories BEGIN
            UPDATE keeper_daily_lists SET body = NULL, body_digest = NULL, publication_state = 'removed'
             WHERE (project_id, list_date) IN (
                SELECT item.project_id, item.list_date
                  FROM keeper_list_item_memories AS member
                  JOIN keeper_list_items AS item USING (item_id)
                 WHERE member.memory_id = OLD.id AND item.list_date IS NOT NULL
             ) AND body IS NOT NULL;
            DELETE FROM keeper_list_items WHERE item_id IN (
                SELECT item_id FROM keeper_list_item_memories WHERE memory_id = OLD.id
            );
            DELETE FROM keeper_proposals WHERE memory_id = OLD.id OR survivor_id = OLD.id;
            DELETE FROM keeper_receipts WHERE memory_id = OLD.id;
            DELETE FROM keeper_verdicts WHERE memory_id = OLD.id OR survivor_id = OLD.id;
            DELETE FROM keeper_session_memories WHERE memory_id = OLD.id;
            DELETE FROM keeper_daily_slots WHERE memory_id = OLD.id;
            DELETE FROM keeper_memory_state WHERE memory_id = OLD.id;
         END;",
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// The profile category each tag a memory was written under maps to. Frozen
/// here, not read from the bundled profile, so the migration means the same
/// thing whatever the profile later says: it is the coding profile's
/// `category_map` as it stood when memories had only tags.
const CATEGORY_IDS: [(&str, &str); 12] = [
    ("PROJECT_RULES", "swe:project-rules"),
    ("ARCHITECTURE", "swe:architecture"),
    ("CONSTRAINTS", "swe:constraints"),
    ("CONFIG_VALUES", "swe:config-values"),
    ("NAMING", "swe:naming"),
    ("USER_DIRECTIVES", "swe:project-rules"),
    ("USER_PREFERENCES", "swe:project-rules"),
    ("CONFIG_DEFAULTS", "swe:config-values"),
    ("ARCHITECTURE_DECISIONS", "swe:architecture"),
    ("ENVIRONMENT", "swe:config-values"),
    ("WORKFLOW_RULES", "swe:project-rules"),
    ("KNOWN_ISSUES", "swe:constraints"),
];

/// The category id the frozen map gives a tag, for writers with no memory
/// context of their own.
pub fn frozen_category_id(tag: &str) -> &'static str {
    CATEGORY_IDS
        .iter()
        .find(|(known, _)| *known == tag)
        .map_or(UNMAPPED_CATEGORY, |(_, id)| *id)
}

/// The category of a tag no profile maps. Magic Context's own; no profile
/// writes an `mc:` id.
pub const UNMAPPED_CATEGORY: &str = "mc:unmapped";

/// The category today's user memories move into. Reserved: only this
/// migration writes it, and the global review files each row into a real
/// category on its first run.
pub const USER_UNSORTED_CATEGORY: &str = "mc:user-unsorted";

/// The tag a moved user memory keeps as its origin category.
pub const USER_MEMORY_TAG: &str = "USER_MEMORY";

/// What a 0.49 workspace shared between its projects when its
/// `share_categories` setting was missing: constraints only, the 0.49
/// dashboard's default. Frozen here with the old tag map, for reading 0.49
/// workspace settings.
pub const WORKSPACE_SHARE_DEFAULT: &str = "CONSTRAINTS";

/// The SQL `CASE` that maps a tag column to its category id.
fn category_case(column: &str) -> String {
    let arms: String = CATEGORY_IDS
        .iter()
        .map(|(tag, id)| format!(" WHEN '{tag}' THEN '{id}'"))
        .collect();
    format!("CASE {column}{arms} ELSE '{UNMAPPED_CATEGORY}' END")
}

/// The columns of the leveled `memories` table, after the identity columns.
const MEMORY_COLUMNS: &str = "
    level TEXT NOT NULL CHECK (level IN ('global', 'workspace', 'project', 'agent')),
    owner_id TEXT NOT NULL,
    category TEXT NOT NULL,
    origin_category TEXT NOT NULL,
    origin_profile TEXT,
    origin_profile_version TEXT,
    origin_profile_digest TEXT,
    content TEXT NOT NULL,
    normalized_hash TEXT NOT NULL,
    importance INTEGER,
    scope TEXT NOT NULL DEFAULT 'project',
    shareable INTEGER NOT NULL DEFAULT 0,
    source_project_id TEXT,
    source_session_id TEXT,
    source_type TEXT DEFAULT 'historian',
    source_agent_id TEXT,
    source_ordinals_json TEXT,
    applies_to_json TEXT,
    overrides_memory_id INTEGER,
    overrides_revision INTEGER,
    authority TEXT NOT NULL DEFAULT 'learned' CHECK (authority IN ('learned', 'policy')),
    epistemic TEXT CHECK (epistemic IS NULL OR epistemic IN ('confirmed', 'claimed')),
    decay_class TEXT,
    sensitive INTEGER NOT NULL DEFAULT 0 CHECK (sensitive IN (0, 1)),
    seen_count INTEGER DEFAULT 1,
    retrieval_count INTEGER DEFAULT 0,
    first_seen_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    last_retrieved_at INTEGER,
    status TEXT DEFAULT 'active',
    expires_at INTEGER,
    verification_status TEXT DEFAULT 'unverified',
    verified_at INTEGER,
    classified_at INTEGER,
    superseded_by_memory_id INTEGER,
    merged_from TEXT,
    metadata_json TEXT,
    mural_cue TEXT,
    mural_cue_hash TEXT,
    mural_cue_at INTEGER,
    mural_cue_rejection_count INTEGER NOT NULL DEFAULT 0,
    safety_critical INTEGER CHECK (safety_critical IN (0, 1)),
    revision INTEGER NOT NULL DEFAULT 1,
    verify_result TEXT,
    verify_files_json TEXT,
    verify_commit TEXT";

/// The columns copied unchanged from the plugin's `memories` table.
const KEPT_COLUMNS: &str = "id, content, normalized_hash, importance, scope, shareable,
    source_session_id, source_type, seen_count, retrieval_count, first_seen_at, created_at,
    updated_at, last_seen_at, last_retrieved_at, status, expires_at, verification_status,
    verified_at, classified_at, superseded_by_memory_id, merged_from, metadata_json, mural_cue,
    mural_cue_hash, mural_cue_at, mural_cue_rejection_count, safety_critical, revision,
    verify_result, verify_files_json, verify_commit";

/// A memory is live while it is active or permanent. Only live memories must
/// be unique for their owner, category and text: mapping twelve tags onto
/// five categories makes some archived history rows repeat, and every writer
/// looks a row up before it adds one.
pub const LIVE: &str = "(status IS NULL OR status IN ('active', 'permanent'))";

/// Rows in tables that reference `memories(id)` whose memory doesn't exist.
/// An old store may already hold some, written while foreign keys were off,
/// so the rebuild is checked against the count it started with.
fn dangling_memory_references(tx: &Transaction) -> rusqlite::Result<i64> {
    let tables: Vec<String> = tx
        .prepare(
            "SELECT DISTINCT m.name FROM sqlite_master m, pragma_foreign_key_list(m.name) f
              WHERE m.type = 'table' AND f.\"table\" = 'memories'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut dangling = 0;
    for table in tables {
        dangling += tx.query_row(
            "SELECT COUNT(*) FROM pragma_foreign_key_check(?1)",
            [&table],
            |row| row.get::<_, i64>(0),
        )?;
    }
    Ok(dangling)
}

/// Remove the write guards the 0.49 Rust transform mode left in the store.
/// That mode recorded each project it took over in `authority_managed` (or
/// `authority_repair_pending` while it repaired one), and the
/// `memories_authority_guard_*` and `notes_authority_guard_*` triggers
/// aborted every memory or note write for such a project unless
/// `context_privilege_state.enabled` was 1. The mode is gone and nothing
/// sets that flag, so a project it never released would refuse those writes
/// for good. The triggers go, then the mode's bookkeeping tables, including
/// `authority_capture_bounds`. `context_privilege_state` stays: the
/// `compartment_history_versions` triggers still read it.
fn drop_write_guards(tx: &Transaction) -> rusqlite::Result<()> {
    let mut sources = Vec::new();
    for table in ["authority_managed", "authority_repair_pending"] {
        let exists: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )?;
        if exists {
            sources.push(format!("SELECT project_path FROM {table}"));
        }
    }
    let guarded: i64 = if sources.is_empty() {
        0
    } else {
        tx.query_row(
            &format!("SELECT COUNT(*) FROM ({})", sources.join(" UNION ")),
            [],
            |row| row.get(0),
        )?
    };
    if !crate::snapshot_paths::is_copy(tx) {
        tracing::info!(
            guarded_count = %guarded,
            "ck-mc: mc.db migration 106 removed the old Rust transform mode's write guards"
        );
    }
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS memories_authority_guard_insert;
         DROP TRIGGER IF EXISTS memories_authority_guard_update;
         DROP TRIGGER IF EXISTS memories_authority_guard_delete;
         DROP TRIGGER IF EXISTS notes_authority_guard_insert;
         DROP TRIGGER IF EXISTS notes_authority_guard_update;
         DROP TRIGGER IF EXISTS notes_authority_guard_delete;
         DROP TABLE IF EXISTS authority_managed;
         DROP TABLE IF EXISTS authority_repair_pending;
         DROP TABLE IF EXISTS authority_capture_bounds;",
    )
}

fn memory_levels_106(tx: &Transaction) -> rusqlite::Result<()> {
    let dangling_before = dangling_memory_references(tx)?;
    drop_write_guards(tx)?;
    // The search triggers and index are rebuilt for the new table below.
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS memories_ai;
         DROP TRIGGER IF EXISTS memories_ad;
         DROP TRIGGER IF EXISTS memories_au;
         DROP TABLE IF EXISTS memories_fts;
         DROP TABLE IF EXISTS memories_v106;",
    )?;
    tx.execute_batch(&format!(
        "CREATE TABLE memories_v106 (id INTEGER PRIMARY KEY AUTOINCREMENT, {MEMORY_COLUMNS});"
    ))?;

    // A placed row keeps what its level record says; an unplaced one belongs
    // to the project it was written in. The placement's `origin_category`
    // holds the category id the writer's profile gave the tag.
    tx.execute_batch(&format!(
        "INSERT INTO memories_v106 ({KEPT_COLUMNS}, level, owner_id, category, origin_category,
             origin_profile, origin_profile_version, origin_profile_digest, source_project_id,
             applies_to_json)
         SELECT m.id, m.content, m.normalized_hash, m.importance, m.scope, m.shareable,
             m.source_session_id, m.source_type, m.seen_count, m.retrieval_count, m.first_seen_at,
             m.created_at, m.updated_at, m.last_seen_at, m.last_retrieved_at, m.status,
             m.expires_at, m.verification_status, m.verified_at, m.classified_at,
             m.superseded_by_memory_id, m.merged_from, m.metadata_json, m.mural_cue,
             m.mural_cue_hash, m.mural_cue_at, m.mural_cue_rejection_count, m.safety_critical,
             m.revision, m.verify_result, m.verify_files_json, m.verify_commit,
             COALESCE(p.level, 'project'), COALESCE(p.owner_id, m.project_path),
             COALESCE(p.origin_category, {case}), m.category,
             p.origin_profile_name, p.origin_profile_version, p.origin_profile_digest,
             m.project_path, p.applies_to_json
           FROM memories m LEFT JOIN memory_placement p ON p.memory_id = m.id;",
        case = category_case("m.category"),
    ))?;

    // New rows must never reuse the id of a memory deleted before the
    // migration: history and sync records still name those ids.
    let sequence: Option<i64> = tx
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'memories'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(sequence) = sequence {
        tx.execute(
            "UPDATE sqlite_sequence SET seq = MAX(seq, ?1) WHERE name = 'memories_v106'",
            [sequence],
        )?;
    }

    move_user_memories(tx)?;

    // Distinct legacy tags (or placements) can give identical live memories
    // the same new key. Preserve their ids and use the existing merge link to
    // point each archived duplicate at the lowest live id.
    tx.execute_batch(&format!(
        "WITH live_rows AS MATERIALIZED (
             SELECT id, MIN(id) OVER (PARTITION BY level, owner_id, category, normalized_hash) AS survivor
               FROM memories_v106 WHERE {LIVE}
         )
         UPDATE memories_v106 SET status = 'archived', superseded_by_memory_id = live_rows.survivor
           FROM live_rows WHERE memories_v106.id = live_rows.id AND live_rows.id <> live_rows.survivor;"
    ))?;

    tx.execute_batch(&format!(
        "DROP TABLE memories;
         ALTER TABLE memories_v106 RENAME TO memories;
         CREATE UNIQUE INDEX idx_memories_owner_key
             ON memories(level, owner_id, category, normalized_hash) WHERE {LIVE};
         CREATE INDEX idx_memories_owner_status ON memories(level, owner_id, status);
         CREATE INDEX idx_memories_owner_status_expires
             ON memories(level, owner_id, status, expires_at);
         CREATE INDEX idx_memories_owner_origin_category
             ON memories(owner_id, status, origin_category);

         -- Search matches the category text a memory was written under, as it
         -- did before the migration, so results don't move. Global memories
         -- stay out of the index: before the migration they lived in their own
         -- table, which search never read, and adding them would shift every
         -- project's ranking. They are indexed when search shows levels.
         CREATE VIRTUAL TABLE memories_fts USING fts5(
             content,
             origin_category,
             content='memories',
             content_rowid='id',
             tokenize='porter unicode61'
         );
         INSERT INTO memories_fts(rowid, content, origin_category)
             SELECT id, content, origin_category FROM memories WHERE level <> 'global';
         CREATE TRIGGER memories_ai AFTER INSERT ON memories WHEN new.level <> 'global' BEGIN
             INSERT INTO memories_fts(rowid, content, origin_category)
             VALUES (new.id, new.content, new.origin_category);
         END;
         CREATE TRIGGER memories_ad AFTER DELETE ON memories WHEN old.level <> 'global' BEGIN
             INSERT INTO memories_fts(memories_fts, rowid, content, origin_category)
             VALUES ('delete', old.id, old.content, old.origin_category);
         END;
         -- Only text the index holds, or a move into or out of the global
         -- level, re-indexes a row; counters, revisions and metadata change
         -- often and would rewrite the index for nothing.
         CREATE TRIGGER memories_au AFTER UPDATE OF content, origin_category, level ON memories BEGIN
             INSERT INTO memories_fts(memories_fts, rowid, content, origin_category)
             SELECT 'delete', old.id, old.content, old.origin_category WHERE old.level <> 'global';
             INSERT INTO memories_fts(rowid, content, origin_category)
             SELECT new.id, new.content, new.origin_category WHERE new.level <> 'global';
         END;"
    ))?;

    // The rebuilt table must resolve every reference the old one did.
    let dangling_after = dangling_memory_references(tx)?;
    if dangling_after > dangling_before {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            std::io::Error::other(format!(
                "the rebuild left {} rows referencing missing memories",
                dangling_after - dangling_before
            )),
        )));
    }

    move_observations(tx)?;

    // The level record now lives on the row. The profile version counter has
    // no reader: the module notices a changed user profile by comparing the
    // profile lines it last put in a session's prompt with the store. The
    // mutation log only told the standalone plugin which memory changes to
    // show in its prompt, and the module computes those from the rows too.
    tx.execute_batch(
        "DROP TABLE IF EXISTS memory_placement;
         DROP TABLE IF EXISTS memory_mutation_log;
         DROP TABLE IF EXISTS user_memories;",
    )?;
    let has_profile_version: bool = tx.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('project_state')
          WHERE name = 'project_user_profile_version'",
        [],
        |row| row.get(0),
    )?;
    if has_profile_version {
        tx.execute_batch("ALTER TABLE project_state DROP COLUMN project_user_profile_version;")?;
    }
    Ok(())
}

/// Today's user memories become global memories in the reserved unsorted
/// category. Each keeps its old id and promotion time in `metadata_json`: the
/// `<user-profile>` block in a session's prompt orders by promotion time, and
/// a prompt built before the migration recorded the old ids, which the next
/// one compares against to tell whether the profile changed.
fn move_user_memories(tx: &Transaction) -> rusqlite::Result<()> {
    let exists: bool = tx.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'user_memories'",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(());
    }
    type UserMemory = (
        i64,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
        i64,
        i64,
    );
    let rows: Vec<UserMemory> = tx
        .prepare(
            "SELECT id, content, status, promoted_at, source_candidate_ids,
                    source_candidate_provenance, created_at, updated_at
               FROM user_memories ORDER BY promoted_at ASC, id ASC",
        )?
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, content, status, promoted_at, candidate_ids, provenance, created_at, updated_at) in
        rows
    {
        let mut metadata = serde_json::json!({
            "user_memory_id": id,
            "promoted_at": promoted_at,
        });
        if let Some(ids) = candidate_ids.as_deref() {
            metadata["source_candidate_ids"] =
                serde_json::from_str(ids).unwrap_or(serde_json::Value::String(ids.to_owned()));
        }
        if let Some(provenance) = provenance {
            metadata["source_candidate_provenance"] = serde_json::Value::String(provenance);
        }
        tx.execute(
            "INSERT INTO memories_v106 (level, owner_id, category, origin_category, content,
                 normalized_hash, source_type, seen_count, retrieval_count, first_seen_at,
                 created_at, updated_at, last_seen_at, status, metadata_json)
             VALUES ('global', 'self', ?1, ?2, ?3, ?4, 'user-review', 1, 0, ?5, ?6, ?7, ?5, ?8, ?9)",
            params![
                USER_UNSORTED_CATEGORY,
                USER_MEMORY_TAG,
                content,
                normalized_hash(&content),
                promoted_at,
                created_at,
                updated_at,
                status,
                metadata.to_string(),
            ],
        )?;
    }
    Ok(())
}

/// Today's user-memory candidates become observations: what a summary
/// noticed about the person, which only the global review turns into
/// memories.
fn move_observations(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_observations (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             content TEXT NOT NULL,
             proposed_category TEXT,
             origin_profile TEXT,
             origin_profile_version TEXT,
             origin_profile_digest TEXT,
             session_id TEXT NOT NULL,
             agent_id TEXT,
             project_id TEXT,
             workspace_id TEXT,
             -- The session's message ordinals the observation came from.
             source_start_ordinal INTEGER,
             source_end_ordinal INTEGER,
             created_at INTEGER NOT NULL,
             consumed_at INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_memory_observations_pending
             ON memory_observations(consumed_at, created_at);",
    )?;
    let exists: bool = tx.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master
          WHERE type = 'table' AND name = 'user_memory_candidates'",
        [],
        |row| row.get(0),
    )?;
    if exists {
        tx.execute_batch(
            "INSERT INTO memory_observations (id, content, session_id, source_start_ordinal,
                 source_end_ordinal, created_at)
             SELECT id, content, session_id, source_compartment_start, source_compartment_end,
                    created_at
               FROM user_memory_candidates;
             DROP TABLE user_memory_candidates;",
        )?;
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_tests.rs"]
pub mod tests;

#[cfg(test)]
#[path = "context_migrations_109_tests.rs"]
mod tests_109;

#[cfg(test)]
#[path = "context_migrations_marked_tests.rs"]
mod marked_tests;

#[cfg(test)]
#[path = "context_migrations_110_tests.rs"]
mod tests_110;

#[cfg(test)]
#[path = "context_migrations_111_tests.rs"]
mod tests_111;

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_112_tests.rs"]
pub mod tests_112;

/// The module's dreamer state, replacing the 0.49 plugin's.
///
/// The plugin kept one queue and one lease per project, and a run record for
/// a whole dream (`dream_queue`, `dream_state`, `dream_runs`), with each
/// task's schedule in `task_schedule_state`. The module schedules each task
/// per owner (a project now; a workspace, the person or an agent later),
/// locks an owner while one of its tasks writes, and records each task run on
/// its own. The plugin's run history is dropped, not carried: its rows
/// describe a different engine and no reader of the new tables can use them.
/// The plugin's per-task resume points (verify's last checked commit, the
/// retrospective's watermark) are dropped too, so those tasks start over once.
/// `retrospective_processed_windows` stays: it records which conversation
/// windows were already read, which is task data, not engine state.
fn dreamer_107(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DROP TABLE IF EXISTS dream_queue;
         DROP TABLE IF EXISTS dream_state;
         DROP TABLE IF EXISTS dream_runs;
         DROP TABLE IF EXISTS task_schedule_state;

         -- One row per owner and task the module has scheduled. `task` is the
         -- profile's task id (`swe:verify`); `schedule` is the cron expression
         -- `next_due_at` was computed from, so a changed setting is noticed.
         -- `next_due_at` is null while the task has no schedule.
         CREATE TABLE dream_schedules (
           level TEXT NOT NULL,
           owner_id TEXT NOT NULL,
           task TEXT NOT NULL,
           schedule TEXT NOT NULL,
           next_due_at INTEGER,
           last_run_at INTEGER,
           last_status TEXT,
           last_error TEXT,
           failures INTEGER NOT NULL DEFAULT 0,
           watermark_json TEXT,
           PRIMARY KEY (level, owner_id, task)
         );
         CREATE INDEX idx_dream_schedules_due ON dream_schedules(next_due_at);

         -- The process writing an owner's memories. A holder renews
         -- `expires_at` while its run lasts; a lapsed row is free to take.
         CREATE TABLE dream_locks (
           level TEXT NOT NULL,
           owner_id TEXT NOT NULL,
           holder TEXT NOT NULL,
           task TEXT NOT NULL,
           acquired_at INTEGER NOT NULL,
           expires_at INTEGER NOT NULL,
           PRIMARY KEY (level, owner_id)
         );

         -- One row per task run. Memory history rows the run writes name it
         -- in their decision key (`dream-run:<id>:...`), so a run can be undone
         -- as one. `batches_json` holds each message's model, runner, child
         -- session and token counts.
         CREATE TABLE dream_task_runs (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           task TEXT NOT NULL,
           kind TEXT NOT NULL,
           level TEXT NOT NULL,
           owner_id TEXT NOT NULL,
           profile TEXT NOT NULL,
           started_at INTEGER NOT NULL,
           ended_at INTEGER,
           outcome TEXT,
           failure_class TEXT,
           error TEXT,
           input_tokens INTEGER NOT NULL DEFAULT 0,
           output_tokens INTEGER NOT NULL DEFAULT 0,
           proposed INTEGER NOT NULL DEFAULT 0,
           applied INTEGER NOT NULL DEFAULT 0,
           dropped_json TEXT,
           batches_json TEXT
         );
         CREATE INDEX idx_dream_task_runs_owner
           ON dream_task_runs(level, owner_id, started_at DESC);",
    )
}

/// Indexed git commits keyed by project and sha.
///
/// The plugin keyed `git_commits`, its vectors and its full-text bookkeeping
/// by sha alone, so a commit could belong to one project only. Two clones of
/// one repository can be two projects (a fork, or a clone without an
/// origin): the second project's sweep could never store a commit the first
/// already held, and its searches never found it. From here each project
/// holds its own row for every commit it indexed.
///
/// Every commit keeps its project and its rowid, and every vector its
/// commit's project. A vector whose commit is already gone is dropped: no
/// reader could reach it, since each one joins the commit. The vectors
/// follow their commit through the foreign key when it is deleted or moves
/// to another project. The full-text index is rebuilt from the commits, one
/// entry per project and sha, so an entry a lost trigger left behind goes;
/// its rowid map and triggers key on both columns.
fn git_commits_per_project_108(tx: &Transaction) -> rusqlite::Result<()> {
    let orphaned: i64 = tx.query_row(
        "SELECT COUNT(*) FROM git_commit_embeddings e
          WHERE NOT EXISTS (SELECT 1 FROM git_commits c WHERE c.sha = e.sha)",
        [],
        |row| row.get(0),
    )?;
    if orphaned > 0 && !crate::snapshot_paths::is_copy(tx) {
        tracing::info!(
            orphaned_count = %orphaned,
            "ck-mc: mc.db migration 108 dropped orphaned commit vectors"
        );
    }
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS git_commits_fts_insert;
         DROP TRIGGER IF EXISTS git_commits_fts_delete;
         DROP TRIGGER IF EXISTS git_commits_fts_update;
         DROP TABLE IF EXISTS git_commits_v108;
         DROP TABLE IF EXISTS git_commit_embeddings_v108;

         -- The plugin's columns in the plugin's order, keyed by project first.
         CREATE TABLE git_commits_v108 (
             sha TEXT NOT NULL,
             project_path TEXT NOT NULL,
             short_sha TEXT NOT NULL,
             message TEXT NOT NULL,
             author TEXT,
             committed_at INTEGER NOT NULL,
             indexed_at INTEGER NOT NULL,
             PRIMARY KEY (project_path, sha)
         );
         INSERT INTO git_commits_v108
                 (rowid, sha, project_path, short_sha, message, author, committed_at, indexed_at)
             SELECT rowid, sha, project_path, short_sha, message, author, committed_at, indexed_at
               FROM git_commits;

         CREATE TABLE git_commit_embeddings_v108 (
             project_path TEXT NOT NULL,
             sha TEXT NOT NULL,
             embedding BLOB NOT NULL,
             model_id TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             PRIMARY KEY (project_path, sha, model_id),
             FOREIGN KEY (project_path, sha) REFERENCES git_commits(project_path, sha)
                 ON DELETE CASCADE ON UPDATE CASCADE
         );
         INSERT INTO git_commit_embeddings_v108 (project_path, sha, embedding, model_id, created_at)
             SELECT c.project_path, e.sha, e.embedding, e.model_id, e.created_at
               FROM git_commit_embeddings e JOIN git_commits c ON c.sha = e.sha;

         DROP TABLE git_commit_embeddings;
         DROP TABLE git_commits;
         DROP TABLE IF EXISTS git_commit_fts_rowid_map;
         ALTER TABLE git_commits_v108 RENAME TO git_commits;
         ALTER TABLE git_commit_embeddings_v108 RENAME TO git_commit_embeddings;
         -- The sweep and search read one project's commits, newest first.
         CREATE INDEX idx_git_commits_project_time ON git_commits(project_path, committed_at DESC);

         DELETE FROM git_commits_fts;
         INSERT INTO git_commits_fts (sha, project_path, message)
             SELECT sha, project_path, message FROM git_commits ORDER BY rowid;
         -- Which full-text entry holds each commit, so a trigger can remove
         -- exactly that entry when the commit changes or goes.
         CREATE TABLE git_commit_fts_rowid_map (
             fts_rowid INTEGER PRIMARY KEY,
             project_path TEXT NOT NULL,
             sha TEXT NOT NULL
         );
         INSERT INTO git_commit_fts_rowid_map (fts_rowid, project_path, sha)
             SELECT rowid, project_path, sha FROM git_commits_fts;
         CREATE INDEX idx_git_commit_fts_rowid_map_commit
             ON git_commit_fts_rowid_map(project_path, sha);

         CREATE TRIGGER git_commits_fts_insert AFTER INSERT ON git_commits BEGIN
             DELETE FROM git_commits_fts WHERE rowid IN (
                 SELECT fts_rowid FROM git_commit_fts_rowid_map
                  WHERE project_path = NEW.project_path AND sha = NEW.sha
             );
             DELETE FROM git_commit_fts_rowid_map
              WHERE project_path = NEW.project_path AND sha = NEW.sha;
             INSERT INTO git_commits_fts (sha, project_path, message)
             VALUES (NEW.sha, NEW.project_path, NEW.message);
             INSERT INTO git_commit_fts_rowid_map (fts_rowid, project_path, sha)
             VALUES (last_insert_rowid(), NEW.project_path, NEW.sha);
         END;
         CREATE TRIGGER git_commits_fts_delete AFTER DELETE ON git_commits BEGIN
             DELETE FROM git_commits_fts WHERE rowid IN (
                 SELECT fts_rowid FROM git_commit_fts_rowid_map
                  WHERE project_path = OLD.project_path AND sha = OLD.sha
             );
             DELETE FROM git_commit_fts_rowid_map
              WHERE project_path = OLD.project_path AND sha = OLD.sha;
         END;
         CREATE TRIGGER git_commits_fts_update
             AFTER UPDATE OF message, project_path, sha ON git_commits BEGIN
             DELETE FROM git_commits_fts WHERE rowid IN (
                 SELECT fts_rowid FROM git_commit_fts_rowid_map
                  WHERE project_path = OLD.project_path AND sha = OLD.sha
             );
             DELETE FROM git_commit_fts_rowid_map
              WHERE project_path = OLD.project_path AND sha = OLD.sha;
             INSERT INTO git_commits_fts (sha, project_path, message)
             VALUES (NEW.sha, NEW.project_path, NEW.message);
             INSERT INTO git_commit_fts_rowid_map (fts_rowid, project_path, sha)
             VALUES (last_insert_rowid(), NEW.project_path, NEW.sha);
         END;",
    )
}

/// The git line a memory was learned on: the branch checked out in the
/// writing session's folder (null when its HEAD was detached) and the commit
/// it was at.
///
/// A repository can have several live lines at once (a release branch and
/// the next version's branch, each in its own worktree), and a memory true on
/// one may be false on another. The verify tasks (the background memory
/// upkeep in `dreamer`) check a memory that names its line against that
/// branch's newest commit. A memory without
/// one, every memory written before this version among them, is changed only
/// where the code it names is the same on every live line.
fn memory_lines_109(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "ALTER TABLE memories ADD COLUMN source_branch TEXT;
         ALTER TABLE memories ADD COLUMN source_commit TEXT;",
    )
}

/// The proposals of the docs-upkeep task (`maintain-docs`): edits to a
/// project's `ARCHITECTURE.md` and `STRUCTURE.md` that a person or an agent
/// may apply ([`crate::docs_proposals`]). The task never writes the files.
///
/// A row keeps what the proposal was based on and what it leads to: the
/// commit of the main checkout it read (`checkout`), and each document's
/// SHA-256 as read and as it would be once applied (null for a document that
/// doesn't exist). Its status is checked against the files whenever it is
/// read: `pending` while both documents still have their base hashes,
/// `applied` once both have the result hashes, `stale` when they changed any
/// other way or a newer proposal replaced it, `dismissed` when the person set
/// it aside. A project has at most one pending proposal.
///
/// `body` is the proposal as the event `docs_proposal` serves it, written
/// once when the proposal is made and never again, so the digest its notice
/// carries always matches. `published_at` is null until that notice is on
/// the bus: the row is its own outbox.
fn docs_proposals_110(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE docs_proposals (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           project TEXT NOT NULL,
           run_id INTEGER,
           created_at INTEGER NOT NULL,
           checkout TEXT NOT NULL,
           base_commit TEXT NOT NULL,
           architecture_base_sha256 TEXT,
           architecture_result_sha256 TEXT,
           structure_base_sha256 TEXT,
           structure_result_sha256 TEXT,
           changes_json TEXT NOT NULL,
           dropped_json TEXT NOT NULL,
           status TEXT NOT NULL
             CHECK (status IN ('pending', 'applied', 'stale', 'dismissed')),
           status_at INTEGER NOT NULL,
           body TEXT NOT NULL,
           published_at INTEGER
         );
         CREATE INDEX idx_docs_proposals_project
           ON docs_proposals(project, status, id DESC);
         CREATE UNIQUE INDEX idx_docs_proposals_one_pending
           ON docs_proposals(project) WHERE status = 'pending';
         CREATE INDEX idx_docs_proposals_unpublished
           ON docs_proposals(id) WHERE published_at IS NULL AND status = 'pending';",
    )
}

/// The attribution facts ([`crate::attribution`]): one row for each child
/// session ck-mc starts on a runner, saying what the child is for, so
/// Astrocyte can charge the child's model spend to the agent, task and
/// project behind it.
///
/// `seq` is the order `attribution.read` serves facts in, and its cursor.
/// `fact_id` is derived from the child the fact describes, so recording the
/// same child twice keeps one row. `body` is the fact as the read and the
/// `attribution_fact` event serve it, written once and never changed. Rows
/// are never updated otherwise or deleted: the table names no session in a
/// column, so session cleanup never reaches it. `published_at_ms` is null
/// until the bus acknowledged the fact's event: the row is its own outbox.
fn attribution_facts_111(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE attribution_facts (
           seq INTEGER PRIMARY KEY AUTOINCREMENT,
           fact_id TEXT NOT NULL UNIQUE,
           body TEXT NOT NULL,
           recorded_at_ms INTEGER NOT NULL,
           published_at_ms INTEGER
         );
         CREATE INDEX idx_attribution_facts_unpublished
           ON attribution_facts(seq) WHERE published_at_ms IS NULL;",
    )
}

/// Memories shared across the user's computers ([`crate::replica`]): a
/// global id on each replicated row (memories, observations, primers), a
/// revision on observations and primers (memories have one), the tables
/// that map global ids, queue changes to send, record skipped messages,
/// keep the stream position and this store's random store id, and record
/// the memories archived because another holds the same fact, and the
/// triggers that capture every change of a replicated column
/// ([`crate::replica::schema::install`]). Rows already
/// in the store are not queued here; a computer sends them when it first
/// joins the stream.
///
/// The old memory sync's tables go (`memory_ops`, `memory_outbox`,
/// `memory_sync_state`). That sync appended each new memory to a device
/// stream of Engram, CortexKit's account backup service, and nothing ever
/// read the stream back; the hub replaces it.
///
/// Unrelated to sharing, and riding the same step: `message_fts_rowid_map`
/// gets an index on `fts_rowid`. The search's session-reach scan looks map
/// rows up by their full-text row, and without it reads the whole map,
/// which takes seconds on a cold disk. A store ck-mc creates gets it here
/// too, since a new store starts from the plugin's last schema and runs
/// every module migration.
///
/// With sharing comes one dreamer per owner across the computers: a run
/// acts only under its owner's role lease, and `dream_task_runs` gains
/// `leases_json`, the roles and generations a run's latest batch was sent
/// under ([`crate::dreamer::store::journal_leases`]).
fn shared_memories_112(tx: &Transaction) -> rusqlite::Result<()> {
    replica_schema::install(tx)?;
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_message_fts_rowid_map_fts_rowid
             ON message_fts_rowid_map(fts_rowid);
         ALTER TABLE dream_task_runs ADD COLUMN leases_json TEXT;",
    )
}

fn history_stretches_113(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE history_stretches (
             session_id TEXT NOT NULL,
             harness TEXT NOT NULL,
             stretch_index INTEGER NOT NULL,
             first_sequence INTEGER NOT NULL,
             last_sequence INTEGER NOT NULL,
             first_message INTEGER NOT NULL,
             last_message INTEGER NOT NULL,
             members INTEGER NOT NULL,
             input_tokens INTEGER NOT NULL,
             input_fingerprint TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             attempts INTEGER NOT NULL DEFAULT 0,
             p1 TEXT,
             p2 TEXT,
             p3 TEXT,
             p4 TEXT,
             p1_tokens INTEGER,
             p2_tokens INTEGER,
             p3_tokens INTEGER,
             p4_tokens INTEGER,
             model TEXT,
             written_at INTEGER,
             next_attempt_at INTEGER,
             PRIMARY KEY (session_id, harness, stretch_index)
         );
         CREATE INDEX idx_history_stretches_last_sequence
             ON history_stretches (session_id, harness, last_sequence);",
    )
}

#[path = "context_migrations_114.rs"]
pub mod retire_114;
use retire_114::session_agent_114;

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_114_tests.rs"]
pub mod tests_114;

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_115_tests.rs"]
pub mod tests_115;

#[cfg(test)]
mod tests_113 {
    use super::*;
    use crate::context_db::{live_schema_version, ContextDb, FRESH_SCHEMA};

    fn store_at_112(path: &std::path::Path) -> Connection {
        let mut conn = Connection::open(path).unwrap();
        conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        let found = live_schema_version(&conn).unwrap();
        assert_eq!(upgrade_through(&mut conn, found, 112).unwrap(), 112);
        conn
    }

    fn has_table(conn: &Connection) -> bool {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'history_stretches')",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn add_summaries(conn: &Connection, count: i64) {
        conn.execute(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1)
             INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                                       title, content, created_at)
             SELECT 's1', 'pi', n, n * 10, n * 10 + 9, 'Work ' || n, 'Summary ' || n, n * 1000
               FROM seq",
            [count],
        )
        .unwrap();
    }

    #[test]
    fn migration_113_payload_only_creates_the_table_and_index() {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};

        static SQL: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let migration = MIGRATIONS.iter().find(|m| m.step.version == 113).unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event: TraceEvent<'_>| {
                if let TraceEvent::Stmt(_, sql) = event {
                    SQL.lock().unwrap().push(sql.trim().to_owned());
                }
            }),
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        (migration.up)(&tx).unwrap();
        tx.commit().unwrap();

        let sql = SQL.lock().unwrap();
        assert_eq!(sql.len(), 4, "{sql:#?}");
        assert!(
            sql[1].starts_with("CREATE TABLE history_stretches"),
            "{sql:#?}"
        );
        assert!(sql[2].starts_with("CREATE INDEX "), "{sql:#?}");
    }

    #[test]
    fn migration_113_upgrades_a_populated_112_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let conn = store_at_112(&path);
        assert!(!has_table(&conn));
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        add_summaries(&conn, 4_000);

        let start = std::time::Instant::now();
        let db = ContextDb::open(&path).unwrap();
        eprintln!(
            "Migration 113 on 4,000 summaries (ContextDb::open): {:?}",
            start.elapsed()
        );
        db.with_connection(|conn| {
            assert_eq!(
                live_schema_version(conn).unwrap(),
                i64::from(SCHEMA_VERSION)
            );
            assert!(has_table(conn));
            assert_eq!(
                conn.query_row("SELECT count(*) FROM compartments", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                4_000
            );
        });
    }

    #[test]
    fn migration_113_fresh_store_has_the_stretch_schema() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create(&dir.path().join("mc.db")).unwrap();
        db.with_connection(|conn| {
            assert_eq!(
                live_schema_version(conn).unwrap(),
                i64::from(SCHEMA_VERSION)
            );
            let columns = conn
                .prepare(
                    "SELECT name, type, \"notnull\", COALESCE(dflt_value, ''), pk
                   FROM pragma_table_info('history_stretches') ORDER BY cid",
                )
                .unwrap()
                .query_map([], |row| {
                    Ok(format!(
                        "{} {} {} {} {}",
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(
                columns,
                [
                    "session_id TEXT 1  1",
                    "harness TEXT 1  2",
                    "stretch_index INTEGER 1  3",
                    "first_sequence INTEGER 1  0",
                    "last_sequence INTEGER 1  0",
                    "first_message INTEGER 1  0",
                    "last_message INTEGER 1  0",
                    "members INTEGER 1  0",
                    "input_tokens INTEGER 1  0",
                    "input_fingerprint TEXT 1  0",
                    "created_at INTEGER 1  0",
                    "attempts INTEGER 1 0 0",
                    "p1 TEXT 0  0",
                    "p2 TEXT 0  0",
                    "p3 TEXT 0  0",
                    "p4 TEXT 0  0",
                    "p1_tokens INTEGER 0  0",
                    "p2_tokens INTEGER 0  0",
                    "p3_tokens INTEGER 0  0",
                    "p4_tokens INTEGER 0  0",
                    "model TEXT 0  0",
                    "written_at INTEGER 0  0",
                    "next_attempt_at INTEGER 0  0",
                ]
            );
            let index = conn
                .prepare(
                    "SELECT i.name FROM pragma_index_list('history_stretches') AS l,
                          pragma_index_info(l.name) AS i WHERE l.origin = 'c' ORDER BY i.seqno",
                )
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(index, ["session_id", "harness", "last_sequence"]);
        });
    }

    #[test]
    fn rollback_113_preserves_the_112_store_and_ignores_a_fork_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut conn = store_at_112(&path);
        add_summaries(&conn, 2);
        conn.execute("INSERT INTO schema_migrations (version, applied_at, description) VALUES (10001, 17, 'fork')", [])
            .unwrap();
        let snapshot = |conn: &Connection| {
            conn.prepare(
                "SELECT json_array(id, session_id, harness, sequence, start_message, end_message, title, content, created_at)
                   FROM compartments UNION ALL
                 SELECT json_array(version, applied_at, description) FROM schema_migrations ORDER BY 1",
            ).unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
                .collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        let before = snapshot(&conn);
        assert_eq!(upgrade_through(&mut conn, 112, 113).unwrap(), 113);
        conn.execute(
            "INSERT INTO history_stretches (session_id, harness, stretch_index, first_sequence,
                last_sequence, first_message, last_message, members, input_tokens, input_fingerprint,
                created_at, p1, p4) VALUES ('s1', 'pi', 1, 1, 2, 10, 29, 2, 100, 'abc', 0, 'long', 'short')",
            [],
        ).unwrap();
        drop(conn);

        assert_eq!(rollback_context_113(&path).unwrap(), 1);
        let mut conn = Connection::open(&path).unwrap();
        // A 112 build reads the same effective version and has no pending migrations.
        let found = live_schema_version(&conn).unwrap();
        assert_eq!(found, 112);
        assert_eq!(upgrade_through(&mut conn, found, 112).unwrap(), 112);
        assert!(!has_table(&conn));
        assert_eq!(snapshot(&conn), before);
    }

    #[test]
    fn rollback_113_failure_after_drop_leaves_a_usable_113_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        drop(super::tests_114::store_at_113(&path));
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_113_delete BEFORE DELETE ON schema_migrations
             WHEN OLD.version = 113 AND NOT EXISTS (
                 SELECT 1 FROM sqlite_schema WHERE name = 'history_stretches'
             ) BEGIN SELECT RAISE(ABORT, 'injected after DROP'); END;",
            )
            .unwrap();

        let error = rollback_context_113(&path).unwrap_err();
        assert!(error.contains("injected after DROP"), "{error}");
        let conn = Connection::open(&path).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), 113);
        assert!(has_table(&conn));
        check_rollback_context_113(&path).unwrap();
    }

    #[test]
    fn rollback_113_check_sees_a_migration_committed_only_to_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut writer = store_at_112(&path);
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        let main_file = std::fs::read(&path).unwrap();

        // Keep the writer open so closing its connection cannot checkpoint 113.
        assert_eq!(upgrade_through(&mut writer, 112, 113).unwrap(), 113);
        assert_eq!(std::fs::read(&path).unwrap(), main_file);
        check_rollback_context_113(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), main_file);
    }

    #[test]
    fn rollback_113_refuses_the_wrong_version_or_a_missing_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut conn = store_at_112(&path);
        let error = rollback_context_113(&path).unwrap_err();
        assert!(error.contains("found 112"), "{error}");
        assert_eq!(upgrade_through(&mut conn, 112, 113).unwrap(), 113);
        conn.execute_batch("DROP TABLE history_stretches").unwrap();
        let error = rollback_context_113(&path).unwrap_err();
        assert!(error.contains("history_stretches is missing"), "{error}");
        assert_eq!(live_schema_version(&conn).unwrap(), 113);
    }
}
