//! Ranges of message ordinals the local search index could not read.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::metadata_keys::search_gaps::key;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Missing,
    Damaged,
    Unsupported,
    Mismatch,
}

impl Reason {
    pub fn lasting(reason: &str) -> Option<Self> {
        Some(match reason {
            "missing" => Self::Missing,
            "damaged" => Self::Damaged,
            "unsupported" => Self::Unsupported,
            "mismatch" => Self::Mismatch,
            _ => return None,
        })
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Damaged => "damaged",
            Self::Unsupported => "unsupported",
            Self::Mismatch => "mismatch",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Gap {
    pub first: u64,
    pub through: u64,
    pub reason: Reason,
}

pub fn read(conn: &Connection, session: &str) -> rusqlite::Result<Vec<Gap>> {
    let value: Option<String> = conn
        .prepare_cached("SELECT value FROM schema_migrations_meta WHERE key=?1")?
        .query_row([key(session)], |row| row.get(0))
        .optional()?;
    value.map_or_else(
        || Ok(Vec::new()),
        |value| {
            serde_json::from_str(&value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        },
    )
}

pub fn clear(tx: &Connection, session: &str) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM schema_migrations_meta WHERE key=?1")?
        .execute([key(session)])?;
    Ok(())
}

fn write(tx: &Connection, session: &str, gaps: &[Gap]) -> rusqlite::Result<()> {
    if gaps.is_empty() {
        return clear(tx, session);
    }
    let value = serde_json::to_string(gaps)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    tx.prepare_cached(
        "INSERT INTO schema_migrations_meta (key,value) VALUES (?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    )?
    .execute(params![key(session), value])?;
    Ok(())
}

/// Called in the same transaction that advances the watermark over `gap`.
pub fn append(tx: &Connection, session: &str, gap: Gap) -> rusqlite::Result<()> {
    let mut gaps = read(tx, session)?;
    match gaps.last_mut() {
        Some(last)
            if last.through.checked_add(1) == Some(gap.first) && last.reason == gap.reason =>
        {
            last.through = gap.through;
        }
        _ => gaps.push(gap),
    }
    write(tx, session, &gaps)
}

/// The entries at the front of `gap` are being written in this transaction.
/// If the recorded range changed while reading them, don't write those entries.
pub fn restore_prefix(
    tx: &Connection,
    session: &str,
    gap: Gap,
    through: u64,
) -> rusqlite::Result<bool> {
    let mut gaps = read(tx, session)?;
    let Some(at) = gaps.iter().position(|held| *held == gap) else {
        return Ok(false);
    };
    if through >= gap.through {
        gaps.remove(at);
    } else {
        gaps[at].first = through + 1;
    }
    write(tx, session, &gaps)?;
    Ok(true)
}

/// Keep only gaps in the prefix the index still covers.
pub fn truncate(tx: &Connection, session: &str, from: u64) -> rusqlite::Result<()> {
    let mut gaps = read(tx, session)?;
    if gaps.last().is_none_or(|last| last.through < from) {
        return Ok(());
    }
    gaps.retain(|gap| gap.first < from);
    if let Some(last) = gaps.last_mut() {
        last.through = last.through.min(from - 1);
    }
    write(tx, session, &gaps)
}
