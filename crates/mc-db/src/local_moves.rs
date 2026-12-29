//! The recorded same-computer moves and why they hold a chat’s rows.

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::metadata_keys::move_in::fence_key;

/// The refusal for a session a move holds on this machine: frozen at the
/// source, staged or being installed at the receiver. Every session also
/// gets it while the journal cannot be read.
pub const SESSION_MOVING: &str = "session_moving";
/// The refusal for a session moved away or archived.
pub const SESSION_MOVED: &str = "session_moved";

pub const SESSION_RETIRED: &str = "session_retired";

pub fn destination(record: &Value) -> Option<SessionRef> {
    if !matches!(record["state"].as_str(), Some("moving" | "moved")) {
        return None;
    }
    Some(SessionRef::new(
        record["runner"].as_str()?,
        record["harness"].as_str()?,
        record["session"].as_str()?,
    ))
}

pub struct SetupMoves(Vec<(SessionRef, Value)>);

/// Why the search indexer writes nothing for a chat: a same-computer move
/// holds its name while it runs or has moved the chat to another name, or a
/// retire is deleting the chat. The indexer also writes nothing for a
/// retired chat whose delete has ended or was parked (no longer retried)
/// while the retire's store fence, the triggers that drop new rows for the
/// chat, still stands, or when another harness owns the chat's search index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalMoveHold {
    Moving,
    Away,
    Retired,
    IndexOwned,
}

impl LocalMoveHold {
    pub fn code(self) -> &'static str {
        match self {
            Self::Moving => SESSION_MOVING,
            Self::Away => SESSION_MOVED,
            Self::Retired => SESSION_RETIRED,
            Self::IndexOwned => "message_index_owned",
        }
    }
}

impl SetupMoves {
    pub fn into_records(self) -> Vec<(SessionRef, Value)> {
        self.0
    }

    /// An ordinary or incoming Setup reads exactly one key. An outgoing
    /// Setup follows the chain in the same SQLite snapshot, so a second
    /// move cannot land halfway through the lookup.
    pub fn read(conn: &mut rusqlite::Connection, at: &SessionRef) -> Result<Self, String> {
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        Self::read_in(&tx, at)
    }

    pub fn read_in(conn: &rusqlite::Connection, at: &SessionRef) -> Result<Self, String> {
        Self::lookup(at, |key| record(conn, key))
    }

    /// The local fence owns a harness/session pair, not a runner. A finished
    /// incoming record lets the destination index under its own name.
    pub fn local_hold(&self) -> Option<LocalMoveHold> {
        let (at, record) = self.0.first()?;
        let to = destination(record)?;
        if record["state"] == "moving" {
            Some(LocalMoveHold::Moving)
        } else if at.harness != to.harness || at.session != to.session {
            Some(LocalMoveHold::Away)
        } else {
            None
        }
    }

    fn lookup(
        at: &SessionRef,
        mut read: impl FnMut(&str) -> Result<Option<Value>, String>,
    ) -> Result<Self, String> {
        let mut records = Vec::new();
        let mut at = at.clone();
        for _ in 0..=16 {
            let record = match read(&fence_key(&at.harness, &at.session)) {
                Ok(Some(record)) => record,
                Ok(None) => break,
                Err(error) if records.is_empty() => return Err(error),
                // A failed later read must not undo the outgoing hold we
                // already found. Its chain is broken at the unreadable row.
                Err(_) => break,
            };
            let next = destination(&record)
                .filter(|_| record["state"] == "moved")
                .filter(|to| at.harness != to.harness || at.session != to.session);
            records.push((at, record));
            let Some(next) = next else { break };
            at = next;
        }
        Ok(Self(records))
    }

    #[cfg(feature = "test-support")]
    pub fn lookup_for_test(
        at: &SessionRef,
        read: impl FnMut(&str) -> Result<Option<Value>, String>,
    ) -> Result<Self, String> {
        Self::lookup(at, read)
    }
}

pub fn record(conn: &Connection, key: &str) -> Result<Option<Value>, String> {
    raw_record(conn, key)?
        .map(|text| parse_record(key, &text))
        .transpose()
}

pub fn parse_record(key: &str, text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|error| format!("move_progress_invalid: {key}: {error}"))
}

pub fn raw_record(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT value FROM schema_migrations_meta WHERE key=?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| e.to_string())
}
