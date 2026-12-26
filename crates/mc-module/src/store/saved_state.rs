//! Reading a chat's saved state, and setting aside a row that can never be
//! read again.
//!
//! The row is the only copy of the chat's queued removals, pending manual
//! summary and answered commands, and the chat's next save replaces it. So a
//! read says which of three things it found: a state, no row at all, or a row
//! it could not turn into a state. Only a chat without a row starts afresh.

use super::*;
use serde_json::{Map, Value};

/// Rows of `sessions` that could not be decoded, kept for repair. Each time a
/// chat's row is set aside, `item` `state` is that row's text and every other
/// item is one text the row refers to, by its id in `state_texts`. `content`
/// has no text type, so SQLite stores the bytes as they were, whatever they
/// are. The key columns are those of every table of a chat, so deleting the
/// chat, or giving it another runner's name, takes these rows along.
///
/// [`set_aside`] makes the table when it keeps the first row, so most stores
/// never have it. The build before this one deletes no retired agent's chat
/// from a store with a table it does not know, and going back to it must cost
/// that only where there is a damaged row to keep.
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS unreadable_states (
    runner TEXT NOT NULL,
    harness TEXT NOT NULL,
    session TEXT NOT NULL,
    kept_at INTEGER NOT NULL,
    item TEXT NOT NULL,
    reason TEXT NOT NULL,
    content BLOB
);
CREATE INDEX IF NOT EXISTS unreadable_states_chat ON unreadable_states(runner, harness, session);";

/// The members that together say which view the runner holds and what it
/// shows. One of them is wrong without the others: a version starting again
/// at 0 beside a cut and a baseline would let the next view be built without
/// the earlier edits. If one can't be read, all start afresh, and Setup reads
/// the view back from the runner.
const VIEW: [&str; 11] = [
    "version",
    "newest_applied",
    "unconfirmed",
    "baseline",
    "cut",
    "pruned_turns",
    "summary_witness",
    "reading_stale",
    "ignored_reading",
    "prompt_views_untrusted",
    "spent_reading",
];

/// A store that gave no answer: it is busy, the disk failed, or the file
/// itself is damaged.
#[derive(Clone, Debug)]
pub struct StoreFault {
    pub(crate) why: String,
    /// SQLite found the file damaged. Every other fault may pass, so its read
    /// is worth trying again; this one gives the same each time.
    pub(crate) damaged: bool,
}

impl From<rusqlite::Error> for StoreFault {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode;
        Self {
            damaged: matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            ),
            why: error.to_string(),
        }
    }
}

impl std::fmt::Display for StoreFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

/// Why a chat's saved state could not be had.
#[derive(Debug)]
pub enum LoadError {
    /// The store could not be read. The state may be whole.
    Unread(StoreFault),
    /// The row was read, but it is not a state: not JSON, a member of a shape
    /// this build does not know, or a text it refers to that is gone. Reading
    /// it again gives the same.
    Undecodable(Box<Undecodable>),
}

/// A row that was read and is not a state.
#[derive(Debug)]
pub struct Undecodable {
    /// The members that could not be decoded, or `state` for the whole row,
    /// each with why.
    failed: Vec<(String, String)>,
    /// What the other members say, and the same as text for the row.
    kept: Option<(Durable, String)>,
}

impl LoadError {
    fn undecodable(failed: Vec<(String, String)>, kept: Option<(Durable, String)>) -> Self {
        Self::Undecodable(Box::new(Undecodable { failed, kept }))
    }

    /// `read`, with a damaged row answered by what of it still decodes.
    pub(crate) fn kept(read: Result<Option<Durable>, Self>) -> Result<Option<Durable>, StoreFault> {
        match read {
            Ok(state) => Ok(state),
            Err(Self::Unread(error)) => Err(error),
            Err(Self::Undecodable(broken)) => Ok(broken.kept.map(|(state, _)| state)),
        }
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unread(error) => write!(f, "the saved state could not be read: {error}"),
            // The reasons can quote the chat's text, so only names are shown.
            Self::Undecodable(broken) => {
                write!(f, "the saved state can't be decoded: {}", broken.names())
            }
        }
    }
}

impl std::error::Error for LoadError {}

impl Undecodable {
    fn names(&self) -> String {
        let names: Vec<&str> = self.failed.iter().map(|(name, _)| name.as_str()).collect();
        names.join(", ")
    }
}

/// Whether `error` says the store could not answer, rather than that what it
/// holds is missing or of another type.
pub(crate) fn store_failed(error: &rusqlite::Error) -> bool {
    use rusqlite::Error;
    !matches!(
        error,
        Error::QueryReturnedNoRows
            | Error::InvalidColumnType(..)
            | Error::IntegralValueOutOfRange(..)
            | Error::FromSqlConversionFailure(..)
            | Error::Utf8Error(..)
    )
}

/// `key`'s saved state on the caller's connection and transaction.
pub(crate) fn read(
    connection: &Connection,
    key: &SessionRef,
) -> Result<Option<Durable>, LoadError> {
    let text: Option<String> = connection
        .query_row(
            "SELECT state FROM sessions WHERE runner = ?1 AND harness = ?2 AND session = ?3",
            params![key.runner, key.harness, key.session],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            if store_failed(&error) {
                LoadError::Unread(error.into())
            } else {
                LoadError::undecodable(vec![("state".into(), error.to_string())], None)
            }
        })?;
    text.map(|text| decode(&text, connection)).transpose()
}

fn decode(text: &str, connection: &Connection) -> Result<Durable, LoadError> {
    let parse = || serde_json::from_str::<Value>(text);
    let whole = |why: String| vec![("state".to_owned(), why)];
    let value = parse().map_err(|error| LoadError::undecodable(whole(error.to_string()), None))?;
    let why = match resolve(value, connection)? {
        Ok(state) => return Ok(state),
        Err(why) => why,
    };
    // Ask for one member at a time which of them fails: each goes into an
    // otherwise fresh state, which only it can keep from decoding.
    let (Ok(Value::Object(stored)), Ok(Value::Object(fresh))) =
        (parse(), serde_json::to_value(Durable::default()))
    else {
        return Err(LoadError::undecodable(whole(why), None));
    };
    let mut kept = fresh.clone();
    let mut failed = Vec::new();
    for (name, value) in stored {
        let mut alone = fresh.clone();
        alone.insert(name.clone(), value.clone());
        match resolve(Value::Object(alone), connection)? {
            Ok(_) => {
                kept.insert(name, value);
            }
            Err(why) => failed.push((name, why)),
        }
    }
    // Every member that is there decodes, so one is missing that every state
    // has. Which one is only in the error's words.
    let missing = failed.is_empty();
    if missing {
        failed = whole(why);
    }
    if missing || failed.iter().any(|(name, _)| VIEW.contains(&name.as_str())) {
        reset(&mut kept, &fresh, &VIEW);
    }
    // The runner may have lost the view this chat worked with, and what said
    // so may be among the members that are gone. The chat's Setup then looks.
    kept.insert("marker_possible".into(), true.into());
    let kept = Value::Object(kept);
    let row = kept.to_string();
    let state = resolve(kept, connection)?.ok();
    Err(LoadError::undecodable(
        failed,
        state.map(|state| (state, row)),
    ))
}

fn reset(kept: &mut Map<String, Value>, fresh: &Map<String, Value>, members: &[&str]) {
    for name in members {
        match fresh.get(*name) {
            Some(value) => kept.insert((*name).to_owned(), value.clone()),
            None => kept.remove(*name),
        };
    }
}

/// `value` as a state, with its texts put back. The outer error is a store
/// that could not be read, the inner one a value that is not a state.
fn resolve(
    mut value: Value,
    connection: &Connection,
) -> Result<Result<Durable, String>, LoadError> {
    use crate::store_text::TextError;
    match crate::store_text::transform(&mut value, connection, false) {
        Ok(()) => {}
        Err(TextError::Unread(error)) => return Err(LoadError::Unread(error.into())),
        Err(TextError::Gone(why)) => return Ok(Err(why)),
    }
    Ok(serde_json::from_value(value).map_err(|error| error.to_string()))
}

/// Copy `key`'s row and its texts to `unreadable_states`, then leave in
/// `sessions` what of it still decodes, or no row, in one transaction. The
/// state that is left is the answer. The row is read again inside the
/// transaction; one that decodes now is left alone.
pub(super) fn set_aside(
    connection: &mut Connection,
    key: &SessionRef,
) -> Result<Option<Durable>, StoreFault> {
    let failed = |error: rusqlite::Error| {
        let fault = StoreFault::from(error);
        StoreFault {
            why: format!("setting its saved state aside failed: {fault}"),
            ..fault
        }
    };
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(failed)?;
    let broken = match read(&transaction, key) {
        Ok(state) => return Ok(state),
        Err(LoadError::Unread(error)) => return Err(error),
        Err(LoadError::Undecodable(broken)) => broken,
    };
    let reasons: Vec<String> = broken
        .failed
        .iter()
        .map(|(name, why)| format!("{name}: {why}"))
        .collect();
    let kept_at = bind_unsigned(crate::app_read::now_ms()).map_err(failed)?;
    transaction.execute_batch(SCHEMA).map_err(failed)?;
    transaction
        .execute(
            "INSERT INTO unreadable_states (runner, harness, session, kept_at, item, reason, content)
             SELECT runner, harness, session, ?4, 'state', ?5, state FROM sessions
              WHERE runner = ?1 AND harness = ?2 AND session = ?3
             UNION ALL
             SELECT r.runner, r.harness, r.session, ?4, r.id, '', t.text
               FROM state_text_refs r JOIN state_texts t ON t.id = r.id
              WHERE r.runner = ?1 AND r.harness = ?2 AND r.session = ?3",
            params![key.runner, key.harness, key.session, kept_at, reasons.join("; ")],
        )
        .map_err(failed)?;
    let names = broken.names();
    let (state, row) = broken.kept.unzip();
    match row {
        Some(row) => transaction.execute(
            "UPDATE sessions SET state = ?4 WHERE runner = ?1 AND harness = ?2 AND session = ?3",
            params![key.runner, key.harness, key.session, row],
        ),
        None => transaction.execute(
            "DELETE FROM sessions WHERE runner = ?1 AND harness = ?2 AND session = ?3",
            params![key.runner, key.harness, key.session],
        ),
    }
    .map_err(failed)?;
    transaction.commit().map_err(failed)?;
    tracing::error!(
        runner = %key.runner,
        harness = %key.harness,
        session = %key.session,
        members = %names,
        started_afresh = state.is_none(),
        "ck-mc: session: parts of its saved state can't be decoded; the whole row is kept in unreadable_states and the chat goes on without those parts"
    );
    Ok(state)
}

#[cfg(test)]
#[path = "saved_state_tests.rs"]
mod tests;
