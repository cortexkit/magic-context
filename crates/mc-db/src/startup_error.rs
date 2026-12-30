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
        Some(Damage {
            store: self,
            code: sqlite_damage_code(error)?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Damage {
    pub store: StoreFile,
    pub code: i32,
}

impl fmt::Display for Damage {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.code & 0xff {
            rusqlite::ffi::SQLITE_CORRUPT => "SQLITE_CORRUPT",
            rusqlite::ffi::SQLITE_NOTADB => "SQLITE_NOTADB",
            _ => "SQLite error",
        };
        write!(out, "{}: {name} ({})", self.store.name(), self.code)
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
