//! Startup must distinguish an unreadable database from an upgrade refusal.

use std::fmt;

use crate::storage_paths::{CONTEXT_DB, SESSION_DB};
pub use mc_base::storage_values::sqlite_damage_code;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreFile {
    Context,
    Sessions,
}

impl StoreFile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Context => CONTEXT_DB,
            Self::Sessions => SESSION_DB,
        }
    }

    pub fn sqlite(
        self,
        error: rusqlite::Error,
        describe: impl FnOnce(rusqlite::Error) -> String,
    ) -> StartupError {
        match self.damage(&error) {
            Some(damage) => StartupError::Damaged(damage, describe(error)),
            None => StartupError::Other(describe(error)),
        }
    }

    pub fn damage(self, error: &rusqlite::Error) -> Option<Damage> {
        let sign = match error {
            // SQLite hands out the bytes of a text without looking at them.
            // Every text here was written as UTF-8, so these bytes changed.
            rusqlite::Error::Utf8Error(..) => Sign::Text,
            error => Sign::Sqlite(sqlite_damage_code(error)?),
        };
        Some(Damage { store: self, sign })
    }
}

/// How a store shows that it is damaged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sign {
    /// SQLite's extended code.
    Sqlite(i32),
    /// The file has no bytes, although it was in use. SQLite takes such a file
    /// for a new database.
    Empty,
    /// The file is gone, but its write-ahead log still holds changes.
    Gone,
    /// SQLite reads the row, but a text in it can't be what was saved.
    Text,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Damage {
    pub store: StoreFile,
    pub sign: Sign,
}

impl fmt::Display for Damage {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}: ", self.store.name())?;
        match self.sign {
            Sign::Sqlite(code) => {
                let name = match code & 0xff {
                    rusqlite::ffi::SQLITE_CORRUPT => "SQLITE_CORRUPT",
                    rusqlite::ffi::SQLITE_NOTADB => "SQLITE_NOTADB",
                    _ => "SQLite error",
                };
                write!(out, "{name} ({code})")
            }
            Sign::Empty => out.write_str("the file is empty"),
            Sign::Gone => out.write_str("the file is missing, but its log is still there"),
            Sign::Text => out.write_str("a saved text is unreadable"),
        }
    }
}

impl std::error::Error for Damage {}

impl From<Damage> for StartupError {
    fn from(damage: Damage) -> Self {
        Self::Damaged(damage, damage.to_string())
    }
}

#[derive(Debug)]
pub enum StartupError {
    Damaged(Damage, String),
    Other(String),
}

impl StartupError {
    pub fn damage(&self) -> Option<Damage> {
        match self {
            Self::Damaged(damage, _) => Some(*damage),
            Self::Other(_) => None,
        }
    }

    pub(crate) fn describe(self, describe: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Damaged(damage, message) => Self::Damaged(damage, describe(message)),
            Self::Other(message) => Self::Other(describe(message)),
        }
    }
}

impl From<String> for StartupError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<&str> for StartupError {
    fn from(error: &str) -> Self {
        Self::Other(error.into())
    }
}

impl fmt::Display for StartupError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Damaged(_, message) | Self::Other(message) => out.write_str(message),
        }
    }
}

impl std::error::Error for StartupError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_that_is_not_utf8_is_damage_and_a_missing_table_is_not() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let text = |sql| {
            conn.query_row(sql, [], |row| row.get::<_, String>(0))
                .unwrap_err()
        };
        let changed = StoreFile::Context.damage(&text("SELECT CAST(x'61ff' AS TEXT)"));
        assert_eq!(changed.unwrap().sign, Sign::Text);
        assert_eq!(StoreFile::Context.damage(&text("SELECT a FROM b")), None);
        assert_eq!(StoreFile::Context.damage(&text("SELECT 1")), None);
    }
}
