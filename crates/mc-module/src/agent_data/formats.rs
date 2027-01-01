//! Which session snapshots this build can install, across `mc.db`
//! schema versions, and the `formats` member `describe` sends.
//!
//! A snapshot records the store version its rows were read at. Between two
//! machines of one fleet the versions match, since a fleet upgrades
//! together. An archive file outlives that: the first store migration after
//! the file was written would make it unrestorable if only the exact
//! version installed. So an older snapshot installs when the tables a move
//! carries ([`super::moved::MOVED`]) had the same shape at its version as at
//! this build's, or one this build has an upgrade step for ([`UPGRADES`]):
//! [`SHAPES`] records that shape's digest per store version.
//!
//! A test computes the digest from a fresh store and fails when it differs
//! from the newest entry. A migration that changes a carried table then has
//! to choose in the same change: write an upgrade step for snapshot rows of
//! the older shape, tested with a recorded snapshot of that version, or add
//! the new version with its new digest, which leaves every older archive
//! unrestorable here. That second choice raises the floor; it is the
//! product owner's decision, never a builder's.

use std::collections::BTreeMap;

use cortexkit_role_agent_data::describe::Formats;

use super::snapshot;
/// Raise when a table or column carried by moves or archives changes shape,
/// not when a migration changes only this computer's local bookkeeping.
pub(crate) const WIRE_SCHEMA_VERSION: i64 = 125;

/// Map the known local-only upgrades to the same carried format. Unexpected
/// live versions still need to fail the sender's or receiver's store check.
pub(super) fn wire_version_for_store(version: i64) -> i64 {
    if version <= i64::from(crate::context_db::SCHEMA_VERSION) {
        version.min(WIRE_SCHEMA_VERSION)
    } else {
        version
    }
}

/// Store version → SHA-256 of the carried tables' shape at that version
/// ([`shape_digest`]), oldest first. The first entry is the floor: no
/// snapshot read at an older version installs. Every entry older than this
/// build's version needs a recorded snapshot of that version in the test
/// data and a test that installs it into a current store, because
/// `describe` lists it as readable.
pub const SHAPES: &[(i64, &str)] = &[
    (
        113,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // Migration 114 changes no carried table, so archives written at 113
    // still install (`store_114_carries_a_chats_tables_as_store_113_did`).
    (
        114,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // Import bookkeeping stays local. A session move carries the same tables as before.
    (
        115,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // Keeper records stay local too, so no carried table changes.
    (
        116,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // The full-text indexes are machine-local, so their rebuild changes no carried table.
    (
        117,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // Capture triggers and the outbox stay on the originating computer.
    (
        118,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // Kept project removal reviews are machine-local bookkeeping.
    (
        119,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // Project removal progress and conditional tombstones do not move with chats.
    (
        120,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // Storage names say where this computer's message index is; the index does not move.
    (
        121,
        "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f",
    ),
    // A chat carries what memory and note numbers mean to it.
    (
        122,
        "e5f2f73e7feebdc3cfbe6071064dbda4d3a52187eefc14539a9c8921176b97b1",
    ),
    // The summary word index is rebuilt from the carried summaries.
    (
        123,
        "e5f2f73e7feebdc3cfbe6071064dbda4d3a52187eefc14539a9c8921176b97b1",
    ),
    // The attempt indexes and compatibility mark stay on the originating computer.
    (
        124,
        "e5f2f73e7feebdc3cfbe6071064dbda4d3a52187eefc14539a9c8921176b97b1",
    ),
    // The offline move ledger is local to the computer that ran the move.
    (
        125,
        "e5f2f73e7feebdc3cfbe6071064dbda4d3a52187eefc14539a9c8921176b97b1",
    ),
];

/// The shape of every version before 122.
const BEFORE_NUMBERS: &str = "9379372e26279c1c05a2591182723ffc957e1daeacf1c302b18080ae86c8f43f";

/// Shapes of older snapshots and the shape this build turns each into. A
/// snapshot from before 122 has no list of numbers: it decodes with none
/// ([`snapshot::decode`]) and installs with none stored, so a number in the
/// chat then means what it means on the receiver.
const UPGRADES: &[(&str, &str)] = &[(
    BEFORE_NUMBERS,
    "e5f2f73e7feebdc3cfbe6071064dbda4d3a52187eefc14539a9c8921176b97b1",
)];

/// The door item format of a snapshot read at store `version`, as `prepare`
/// names it and `incompatible_version` reports it. The published `context.db`
/// suffix is a format identifier, independent of the store's filename.
pub fn format(version: i64) -> String {
    format!("{}+context.db/{version}", snapshot::FORMAT)
}

/// Whether this build installs a snapshot read at store `version`: its own
/// version always, an older one listed with this build's shape digest or
/// with one it can upgrade ([`UPGRADES`]), and never a newer one, whatever
/// its shape.
pub fn readable(version: i64) -> bool {
    with_shapes(|shapes| readable_in(shapes, version))
}

fn readable_in(shapes: &[(i64, &str)], version: i64) -> bool {
    readable_at(shapes, version, WIRE_SCHEMA_VERSION)
}

fn readable_at(shapes: &[(i64, &str)], version: i64, current: i64) -> bool {
    if version == current {
        return true;
    }
    if version > current {
        return false;
    }
    let digest = |wanted: i64| {
        shapes
            .iter()
            .find(|(listed, _)| *listed == wanted)
            .map(|(_, digest)| *digest)
    };
    matches!(
        (digest(version), digest(current)),
        (Some(old), Some(now)) if old == now || UPGRADES.contains(&(old, now))
    )
}

#[cfg(test)]
pub(crate) fn all_versions_since_floor_are_readable(shapes: &[(i64, &str)], current: i64) -> bool {
    (113..=current).all(|version| readable_at(shapes, version, current))
}

/// `describe`'s `formats`: this build writes one format for every ref kind
/// it declares, and reads every store version from the floor to its own
/// whose carried tables have its shape, oldest first.
pub fn formats(ref_kinds: &[String]) -> Formats {
    let current = WIRE_SCHEMA_VERSION;
    let writes = ref_kinds
        .iter()
        .map(|kind| (kind.clone(), format(current)))
        .collect::<BTreeMap<_, _>>();
    let floor = with_shapes(|shapes| shapes.first().map_or(current, |(version, _)| *version));
    let reads = (floor.min(current)..=current)
        .filter(|version| readable(*version))
        .map(format)
        .collect();
    Formats::new(writes, reads)
}

#[cfg(not(test))]
fn with_shapes<T>(read: impl FnOnce(&[(i64, &str)]) -> T) -> T {
    read(SHAPES)
}

#[cfg(test)]
thread_local! {
    /// A test's stand-in for [`SHAPES`], so a synthetic older version can be
    /// proven to install without shipping it in the product table.
    static TEST_SHAPES: std::cell::RefCell<Option<Vec<(i64, &'static str)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn with_shapes<T>(read: impl FnOnce(&[(i64, &str)]) -> T) -> T {
    let shapes = TEST_SHAPES.with(|shapes| shapes.borrow().clone());
    match shapes {
        Some(shapes) => read(&shapes),
        None => read(SHAPES),
    }
}

/// Replaces [`SHAPES`] on this thread until dropped. The receiver checks the
/// version on the task that handles the request, which a current-thread test
/// runtime runs on the test's own thread.
#[cfg(test)]
pub(crate) struct TestShapes;

#[cfg(test)]
impl TestShapes {
    pub(crate) fn set(shapes: Vec<(i64, &'static str)>) -> Self {
        TEST_SHAPES.with(|slot| *slot.borrow_mut() = Some(shapes));
        Self
    }
}

#[cfg(test)]
impl Drop for TestShapes {
    fn drop(&mut self) {
        TEST_SHAPES.with(|slot| *slot.borrow_mut() = None);
    }
}

/// The SHA-256 of the carried tables' shape in `conn`'s store: per table of
/// [`super::moved::MOVED`], in its order, every column of the store's table
/// in column order with its declared type, NOT NULL, primary-key position,
/// default, whether a snapshot carries it and how the move treats it, then
/// the table's unique indexes. A column a snapshot does not carry installs
/// as its default, so a changed default or a new NOT NULL column changes the
/// digest like a changed carried column does. The summary word-index triggers
/// stay local and only fill that index. The attempt lookup index also stays
/// local; as a non-unique index it does not constrain the carried rows.
#[cfg(test)]
pub(crate) fn shape_digest(conn: &rusqlite::Connection) -> Result<String, String> {
    Ok(snapshot::sha256_hex(shape_text(conn)?.as_bytes()))
}

/// The text [`shape_digest`] hashes, one line per fact, so a failing test
/// can show what changed. A store from before the list of numbers is
/// described without it.
#[cfg(test)]
pub(crate) fn shape_text(conn: &rusqlite::Connection) -> Result<String, String> {
    use super::moved::{self, Mark, Reassigned, Required, MOVED};

    let error = |error: rusqlite::Error| error.to_string();
    let mut text = format!(
        "publication selection {}\ninstall ownership {}\n",
        normalized_sql(&moved::publications()),
        normalized_sql(moved::OWNED_PUBLICATIONS)
    );
    let version = crate::context_db::live_schema_version(conn).map_err(error)?;
    for table in MOVED {
        if snapshot::added_after(table, version) {
            continue;
        }
        text.push_str(&format!("table {}\n", table.name));
        text.push_str(&format!(
            "inventory id={:?}|key={:?}|id_names={:?}|scope={:?}|order={}\n",
            table.id, table.key, table.id_names, table.scope, table.order_by
        ));
        let schema = conn
            .prepare(
                "SELECT type, name, sql FROM sqlite_schema
             WHERE tbl_name = ?1 AND type IN ('table', 'index', 'trigger') AND sql IS NOT NULL
                AND name NOT GLOB 'compartments_fts_*'
                AND name != 'idx_memory_stage_attempts_session'
             ORDER BY type, name",
            )
            .and_then(|mut s| {
                s.query_map([table.name], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(error)?;
        for (kind, name, sql) in schema {
            // SQLite appends the local FTS column to the CREATE TABLE text.
            // Keep the published shape of the carried rows, not their index.
            let sql = if kind == "table" && name == "compartments" {
                sql.replacen(", words_key TEXT,", ",", 1)
            } else {
                sql
            };
            text.push_str(&format!("{kind} {name} {}\n", normalized_sql(&sql)));
        }
        let fks = conn.prepare("SELECT json_array(id, seq, \"table\", \"from\", \"to\", on_update, on_delete, \"match\")
             FROM pragma_foreign_key_list(?1) ORDER BY id, seq").and_then(|mut s| {
                 s.query_map([table.name], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()
             }).map_err(error)?;
        for fk in fks {
            text.push_str(&format!("foreign key {fk}\n"));
        }
        let mut statement = conn
            .prepare(
                "SELECT name, type, \"notnull\", pk, dflt_value FROM pragma_table_info(?1) ORDER BY cid",
            )
            .map_err(error)?;
        let columns = statement
            .query_map([table.name], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(error)?;
        if columns.is_empty() {
            return Err(format!("{} is not in this store", table.name));
        }
        for (name, declared, not_null, pk, default) in columns {
            if table.name == "compartments" && name == "words_key" {
                let excluded =
                    matches!(table.column(&name).map(|c| c.mark), Some(Mark::Excluded(_)));
                if declared != "TEXT" || not_null != 0 || pk != 0 || default.is_some() || !excluded
                {
                    return Err("the local summary word key must install as NULL".into());
                }
                continue;
            }
            let mark = match table.column(&name).map(|column| column.mark) {
                None => "unlisted".to_owned(),
                Some(Mark::Value) => "value".to_owned(),
                Some(Mark::Reference { table, required }) => {
                    let required = match required {
                        Required::Always => "always".to_owned(),
                        Required::Never => "never".to_owned(),
                        Required::When { column, value } => format!("when {column}={value}"),
                    };
                    format!("reference {table} {required}")
                }
                Some(Mark::Reassigned(how)) => format!(
                    "reassigned {}",
                    match how {
                        Reassigned::SessionId => "session_id",
                        Reassigned::Harness => "harness",
                        Reassigned::CommitOrder => "commit_order",
                        Reassigned::FactState => "fact_state",
                        Reassigned::Reservation => "reservation",
                        Reassigned::MemoryNumbers => "memory_numbers",
                        Reassigned::NoteNumbers => "note_numbers",
                    }
                ),
                Some(Mark::Excluded(_)) => "excluded".to_owned(),
            };
            let carried = table
                .column(&name)
                .is_some_and(|column| column.mark.carried());
            text.push_str(&format!(
                "column {name}|{declared}|notnull={not_null}|pk={pk}|default={}|carried={carried}|{mark}\n",
                default.as_deref().unwrap_or("NULL")
            ));
        }
        let mut statement = conn
            .prepare("SELECT name, partial FROM pragma_index_list(?1) WHERE \"unique\" = 1")
            .map_err(error)?;
        let indexes = statement
            .query_map([table.name], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(error)?;
        let mut lines = Vec::new();
        for (index, partial) in indexes {
            let columns = conn
                .prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")
                .and_then(|mut statement| {
                    statement
                        .query_map([&index], |row| row.get::<_, Option<String>>(0))?
                        .collect::<Result<Vec<_>, _>>()
                })
                .map_err(error)?
                .into_iter()
                .map(|name| name.unwrap_or_else(|| "<expression>".to_owned()))
                .collect::<Vec<_>>()
                .join(",");
            lines.push(format!("unique partial={partial} ({columns})\n"));
        }
        lines.sort();
        text.extend(lines);
    }
    Ok(text)
}

/// Ignore runs of whitespace outside literals and identifiers without
/// changing a quoted value (such as a default, predicate or CHECK).
#[cfg(test)]
fn normalized_sql(sql: &str) -> String {
    let mut text = String::new();
    let mut quote = None;
    let mut spacing = false;
    let mut chars = sql.trim().chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(end) = quote {
            text.push(c);
            if c == end {
                quote = None;
            }
        } else if c.is_ascii_whitespace() {
            spacing = true;
        } else {
            if spacing {
                text.push(' ');
                spacing = false;
            }
            if c == '-' && chars.peek() == Some(&'-') {
                // Skip SQL line comments, keeping the token separator.
                chars.by_ref().take_while(|c| *c != '\n').for_each(drop);
                spacing = !text.is_empty() && !text.ends_with(' ');
                continue;
            }
            quote = match c {
                '\'' | '"' | '`' => Some(c),
                '[' => Some(']'),
                _ => None,
            };
            text.push(c);
        }
    }
    text.trim().to_owned()
}

#[cfg(test)]
#[path = "formats_tests.rs"]
mod tests;
