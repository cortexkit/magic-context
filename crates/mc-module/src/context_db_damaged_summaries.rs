//! Copies of summaries that can't be decoded, in a folder beside `mc.db`.
//!
//! A chat goes on without such a summary, and its next one takes the same
//! number, so the row has to go. The row can be the only place that still
//! holds the text, and what a person can make of it is more than this build
//! can. So the rows are written to a file before they are deleted.
//!
//! It is a file and not a table in the store, because an earlier build deletes
//! no retired agent's chat from a store with a table it does not know.
//!
//! A file belongs to its chat: whatever deletes the chat deletes it
//! ([`remove`]), and a start deletes the files of chats that are gone
//! ([`sweep`]).

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::agent_data::{door::hex, snapshot::sha256_hex, source::chat_gone};
use crate::retire::move_records::left_for;

#[derive(Serialize)]
struct Contents<'a> {
    harness: &'a str,
    session: &'a str,
    copied_at_ms: u64,
    /// Each row's columns by name.
    rows: Vec<Map<String, Value>>,
}

/// What [`sweep`] reads of [`Contents`].
#[derive(Deserialize)]
struct Owner {
    harness: String,
    session: String,
}

fn folder(context_db: &Path) -> PathBuf {
    context_db.with_file_name("damaged-summaries")
}

/// How many files there are, of any chat.
pub(crate) fn count(context_db: &Path) -> usize {
    std::fs::read_dir(folder(context_db)).map_or(0, |files| files.flatten().count())
}

/// A harness or session id as part of a file name, which can hold neither
/// every character nor every length.
fn key(id: &str) -> String {
    sha256_hex(id.as_bytes())[..32].to_owned()
}

/// How the names of a chat's files begin, under `harness` or under any.
fn prefix(harness: Option<&str>, session: &str) -> String {
    match harness {
        Some(harness) => format!("{}-{}-", key(session), key(harness)),
        None => format!("{}-", key(session)),
    }
}

/// The file of the rows from the one with id `first` on. A row id is never
/// used again, so a second try writes the same file and another damage another.
fn file(context_db: &Path, harness: &str, session: &str, first: i64) -> PathBuf {
    folder(context_db).join(format!("{}{first}.json", prefix(Some(harness), session)))
}

/// A value with the type SQLite holds it in. The wrong type can be the damage,
/// and JSON alone has no bytes and no infinite number.
fn typed(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => json!({"integer": number}),
        ValueRef::Real(number) => json!({"real": number.to_string()}),
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => json!({"text": text}),
            Err(_) => json!({"text_hex": hex(bytes)}),
        },
        ValueRef::Blob(bytes) => json!({"blob_hex": hex(bytes)}),
    }
}

/// Write the chat's summaries from `sequence` on to a file, for the caller's
/// transaction to delete them. An error means that they must stay.
pub(super) fn copy(
    tx: &Connection,
    context_db: &Path,
    harness: &str,
    session: &str,
    sequence: i64,
) -> Result<(), String> {
    let mut ids: Vec<i64> = Vec::new();
    let mut lengths: Vec<usize> = Vec::new();
    let mut rows = Vec::new();
    let mut read = || -> rusqlite::Result<()> {
        // The rows the delete takes, whatever is in them.
        let mut statement = tx.prepare_cached(
            "SELECT * FROM compartments
              WHERE session_id = ?1 AND harness = ?2 AND sequence >= ?3 ORDER BY id",
        )?;
        let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let mut found = statement.query(params![session, harness, sequence])?;
        while let Some(row) = found.next()? {
            let mut columns = Map::new();
            let mut length = 0;
            for (index, name) in names.iter().enumerate() {
                let value = row.get_ref(index)?;
                if let ValueRef::Text(text) = value {
                    length += text.len();
                }
                columns.insert(name.clone(), typed(value));
            }
            ids.push(row.get("id")?);
            lengths.push(length);
            rows.push(columns);
        }
        Ok(())
    };
    let failed = |error: String| {
        format!(
            "summaries that can't be decoded could not be copied, so they are not deleted: {error}"
        )
    };
    read().map_err(|error| failed(error.to_string()))?;
    let Some(first) = ids.first() else {
        return Ok(());
    };
    let file = file(context_db, harness, session, *first);
    let contents = Contents {
        harness,
        session,
        copied_at_ms: crate::app_read::now_ms(),
        rows,
    };
    let bytes = serde_json::to_vec_pretty(&contents).map_err(|error| failed(error.to_string()))?;
    crate::private_permissions::write_file_atomic(&file, &bytes)
        .map_err(|error| failed(error.to_string()))?;
    tracing::warn!(
        %session,
        %harness,
        summary_ids = %joined(&ids),
        text_bytes = %joined(&lengths),
        path = %file.display(),
        "ck-mc: session: summaries that can't be decoded were copied to a file; the session's next summary replaces them"
    );
    Ok(())
}

fn joined<T: ToString>(numbers: &[T]) -> String {
    let numbers: Vec<String> = numbers.iter().map(T::to_string).collect();
    numbers.join(",")
}

/// Delete the copies of an erased chat, under `harness` or, without one,
/// under every harness.
pub(crate) fn remove(
    context_db: &Path,
    harness: Option<&str>,
    session: &str,
) -> Result<(), String> {
    let prefix = prefix(harness, session);
    remove_files(&folder(context_db), |name| {
        // A write a crash cut short left the text under the file's name
        // with a dot before it.
        name.trim_start_matches('.').starts_with(&prefix)
    })
    .map_err(|error| format!("the copies of its damaged summaries could not be deleted: {error}"))
}

fn remove_files(folder: &Path, chosen: impl Fn(&str) -> bool) -> io::Result<()> {
    let entries = match std::fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        if chosen(&entry.file_name().to_string_lossy()) {
            std::fs::remove_file(entry.path())?;
        }
    }
    // Refused while a file is left.
    let _ = std::fs::remove_dir(folder);
    Ok(())
}

/// Delete the copies of chats this computer no longer has, such as one that
/// moved to another computer, and what an ended process did not finish writing.
/// Run it before anything writes.
pub(crate) fn sweep(context_db: &Path) {
    let folder = folder(context_db);
    if !folder.exists() {
        return;
    }
    let Ok(conn) = Connection::open_with_flags(context_db, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return;
    };
    let swept = remove_files(&folder, |name| {
        if name.starts_with('.') {
            return true;
        }
        // One that can't be read is left for a person to look at.
        std::fs::read(folder.join(name))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Owner>(&bytes).ok())
            .is_some_and(|chat| gone(&conn, chat))
    });
    if let Err(error) = swept {
        tracing::warn!(
            %error,
            "ck-mc: copies of damaged summaries of chats that are gone could not be deleted; the next start tries again"
        );
    }
}

/// Whether nothing is left of the chat here, under the name it had when the
/// copy was made or one it got since by moving to another harness.
fn gone(conn: &Connection, chat: Owner) -> bool {
    let mut name = (chat.harness, chat.session);
    let mut seen = BTreeSet::new();
    while seen.insert(name.clone()) {
        if !chat_gone(conn, &name.0, &name.1) {
            return false;
        }
        match left_for(conn, &name.0, &name.1) {
            Ok(Some(next)) => name = next,
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
    true
}

#[cfg(test)]
#[path = "context_db_damaged_summaries_tests.rs"]
pub(crate) mod tests;
