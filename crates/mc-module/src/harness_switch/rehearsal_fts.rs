use std::collections::BTreeMap;
use std::time::Instant;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use super::{millis, Pair, Result};

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Level {
    Content,
    Postings,
}

impl Level {
    pub(super) fn from_env() -> Result<Self> {
        match std::env::var("MC_SWITCH_FTS").as_deref() {
            Ok("content") => Ok(Self::Content),
            Ok("postings") | Err(std::env::VarError::NotPresent) => Ok(Self::Postings),
            _ => Err("MC_SWITCH_FTS must be content or postings".into()),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Internal,
    External(&'static str),
    PartialExternal(&'static str),
    Contentless,
}

const INDEXES: &[(&str, Kind)] = &[
    ("message_history_fts", Kind::Internal),
    ("git_commits_fts", Kind::Internal),
    ("primers_fts", Kind::External("primers")),
    ("memories_fts", Kind::PartialExternal("memories")),
    ("compartments_fts", Kind::Contentless),
];

impl Kind {
    pub(super) fn postings(self, level: Level) -> bool {
        level == Level::Postings || matches!(self, Self::PartialExternal(_) | Self::Contentless)
    }
}

/// Verify the actual declarations before using a consistency command that
/// assumes a content layout. A new or contentless index needs its own rule.
pub(super) fn inventory(conn: &Connection, store: &str) -> Result<BTreeMap<&'static str, Kind>> {
    let contentful = store == "context"
        && crate::context_db::live_schema_version(conn)?
            >= crate::context_migrations::cjk_117::VERSION;
    let mut statement = conn.prepare("SELECT name,sql FROM main.sqlite_schema WHERE type='table' AND upper(sql) LIKE 'CREATE VIRTUAL TABLE%' ORDER BY name")?;
    let mut rows = statement.query([])?;
    let mut known = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let sql: String = row.get(1)?;
        let Some(&(table, mut kind)) = INDEXES
            .iter()
            .find(|(table, _)| store == "context" && *table == name)
        else {
            return Err(format!("unclassified virtual table {store}.{name}").into());
        };
        let compact: String = sql
            .to_ascii_lowercase()
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        if contentful && !matches!(kind, Kind::Contentless) {
            kind = Kind::Internal;
        }
        let matches_layout = compact.contains("usingfts5(")
            && match kind {
                Kind::Internal => !compact.contains("content="),
                Kind::Contentless => {
                    compact.contains("content=''") && !compact.contains("contentless_delete=1")
                }
                Kind::External(content) | Kind::PartialExternal(content) => {
                    compact.contains(&format!("content='{content}'"))
                        && compact.contains("content_rowid='id'")
                }
            };
        if !matches_layout {
            return Err(format!("unclassified FTS content layout for {store}.{name}").into());
        }
        known.insert(table, kind);
    }
    Ok(known)
}

pub(super) fn consistency(pair: &Pair) -> Result<f64> {
    let started = Instant::now();
    for (store, path) in [("context", &pair.context), ("sessions", &pair.sessions)] {
        let conn = open(store, path)?;
        for (table, kind) in inventory(&conn, store)? {
            let quoted = crate::move_batches::quoted(table);
            let sql = match kind {
                // FTS5 checks a matching external document only when rank
                // is 1. The memory index intentionally omits global memories.
                Kind::External(_) => {
                    format!("INSERT INTO {quoted}({quoted},rank) VALUES('integrity-check',1)")
                }
                _ => format!("INSERT INTO {quoted}({quoted}) VALUES('integrity-check')"),
            };
            conn.execute_batch(&sql).map_err(|error| {
                format!("FTS integrity-check failed in {store}.{table}: {error}")
            })?;
        }
    }
    Ok(millis(started.elapsed()))
}

pub(crate) fn open(store: &str, path: &std::path::Path) -> rusqlite::Result<Connection> {
    if store == "context" {
        crate::sqlite_checkpoint::open_context(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
    } else {
        Connection::open(path)
    }
}
