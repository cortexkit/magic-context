//! A project move may change an open chat, never a frozen or released one.
//! The durable move journal names those chats even when agent-data is off.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use rusqlite::Connection;

use super::store::Table;
use crate::agent_data::journal;

pub(super) enum Holds {
    Readable(BTreeSet<(String, String)>),
    Unreadable,
}

impl Holds {
    pub fn read(conn: &Connection) -> Self {
        let Some(db) = conn.path().filter(|path| !path.is_empty()) else {
            return Self::Readable(BTreeSet::new());
        };
        static UNREADABLE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
        let path = journal::path(Path::new(db));
        let mut unreadable = UNREADABLE.lock().expect("project mover journal warnings");
        match journal::read(&path) {
            Ok(contents) => {
                if unreadable.remove(&path) {
                    tracing::info!("ck-mc: the agent-data journal is readable again; project re-keying of open chats may resume");
                }
                Self::Readable(
                    contents
                        .sessions
                        .into_iter()
                        .filter(|entry| entry.moving.is_some() || entry.released.is_some())
                        .map(|entry| (entry.session, entry.harness))
                        .collect(),
                )
            }
            Err(_) => {
                if unreadable.insert(path) {
                    tracing::warn!("ck-mc: the agent-data journal cannot be read; project re-keying leaves chat rows under their current ids until it is repaired");
                }
                Self::Unreadable
            }
        }
    }

    /// Predicate shared by the search for outstanding legacy keys and the
    /// batch selects. A held row is not unfinished mover work. Project data
    /// whose session id is only provenance is not held with a chat.
    pub fn eligible(&self, table: &Table) -> String {
        let name = super::store::quoted(&table.name);
        let ownership = match table.name.as_str() {
            "memory_publications" => format!("p.publication_id = {name}.publication_id"),
            "memory_pending_facts" | "memory_stage_attempts" | "memory_activity_ledger" => {
                format!("p.publication_id = {name}.publication_id")
            }
            "memory_decision_receipts" => format!("p.publication_id = (SELECT publication_id FROM memory_pending_facts WHERE id = {name}.fact_id)"),
            _ => String::new(),
        };
        let is_chat = table.has("session_id") || !ownership.is_empty();
        if !is_chat {
            return "1".into();
        }
        let Self::Readable(held) = self else {
            return "0".into();
        };
        if held.is_empty() {
            return "1".into();
        }
        // SQL uses a literal only for this sorted list of input values;
        // quote apostrophes as SQLite literal escapes, not as JSON escapes.
        let json = serde_json::to_string(held)
            .expect("session holds serialize")
            .replace('\'', "''");
        let rows = format!("json_each('{json}') AS hold");
        let session = "json_extract(hold.value, '$[0]')";
        let harness = "json_extract(hold.value, '$[1]')";
        let mut matching = Vec::new();
        if table.has("session_id") {
            let mut direct = format!("{name}.session_id = {session}");
            if table.has("harness") {
                direct.push_str(&format!(" AND {name}.harness = {harness}"));
            }
            matching.push(format!("({direct})"));
        }
        if !ownership.is_empty() {
            matching.push(format!(
                "EXISTS (SELECT 1 FROM memory_publications p
                JOIN memory_stage_attempts first ON first.publication_id = p.publication_id
                WHERE {ownership} AND p.source_session_id = {session}
                AND first.stage = 'turn_one' AND first.session_id = p.source_session_id
                AND first.harness = {harness})"
            ));
        }
        format!(
            "NOT EXISTS (SELECT 1 FROM {rows} WHERE {})",
            matching.join(" OR ")
        )
    }
}
