use std::{
    collections::BTreeSet,
    sync::{Mutex, PoisonError},
};

use mc_share::{
    store::{Credit, RememberedMessage, Row, State},
    wire::Carried,
    Content, Rank, Stamp, Version,
};
use miniz_oxide::{deflate::compress_to_vec_zlib, inflate::decompress_to_vec_zlib_with_limit};
use rusqlite::{
    params,
    types::{Type, ValueRef},
    Connection, OptionalExtension,
};
use serde::{de::DeserializeOwned, Serialize};

use super::{ordered, unsigned, STATE};

/// The stored bytes themselves are wrong, for example text that isn't UTF-8.
/// Reading them again gives the same answer, unlike a busy or full database.
pub(crate) fn unreadable(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::Utf8Error(..)
    )
}

/// Whether a row's damage is news. It is met again with every read, so each
/// kind is said once per row and start.
pub(crate) fn first_report(what: &'static str, id: &str) -> bool {
    static REPORTED: Mutex<BTreeSet<(&'static str, String)>> = Mutex::new(BTreeSet::new());
    REPORTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((what, id.to_owned()))
}

fn encode(value: &impl Serialize) -> rusqlite::Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> rusqlite::Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Blob, Box::new(error)))
}

pub(super) fn blob<'a>(row: &'a rusqlite::Row<'_>, index: usize) -> rusqlite::Result<&'a [u8]> {
    match row.get_ref(index)? {
        ValueRef::Blob(bytes) => Ok(bytes),
        other => Err(rusqlite::Error::InvalidColumnType(
            index,
            row.as_ref().column_name(index)?.into(),
            other.data_type(),
        )),
    }
}

pub(super) fn version(blob: &[u8]) -> rusqlite::Result<(Version, usize)> {
    // Bound inflation by the stored decoded size. This also accommodates
    // private versions, which need not fit in a mailbox message.
    let (size, compressed) = blob
        .split_first_chunk::<8>()
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let size =
        usize::try_from(u64::from_be_bytes(*size)).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let bytes = decompress_to_vec_zlib_with_limit(compressed, size)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    if bytes.len() != size {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok((decode(&bytes)?, size))
}

fn freeze(v: &Version) -> rusqlite::Result<Vec<u8>> {
    // Preserve the complete record, including fields unknown to this binary.
    let bytes = encode(v)?;
    let mut blob = (bytes.len() as u64).to_be_bytes().to_vec();
    blob.extend(compress_to_vec_zlib(&bytes, 1));
    Ok(blob)
}

pub(crate) fn state_and_change(conn: &Connection) -> rusqlite::Result<(State, u64)> {
    Ok(conn
        .prepare_cached(STATE)?
        .query_row([], |r| {
            let state = match r.get_ref(0)? {
                ValueRef::Null => State::default(),
                _ => decode(blob(r, 0)?)?,
            };
            Ok((state, unsigned(r.get(1)?)))
        })
        .optional()?
        .unwrap_or_default())
}

pub(super) fn save_state(conn: &Connection, state: &State, change: u64) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO shared_state(singleton, body, change_counter) VALUES (1, ?1, ?2)
         ON CONFLICT(singleton) DO UPDATE SET body = excluded.body, change_counter = excluded.change_counter",
    )?.execute(params![encode(state)?, ordered(change)])?;
    Ok(())
}

pub(crate) fn save_change(conn: &Connection, change: u64) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO shared_state(singleton, change_counter) VALUES (1, ?1)
         ON CONFLICT(singleton) DO UPDATE SET change_counter = excluded.change_counter",
    )?
    .execute([ordered(change)])?;
    Ok(())
}

fn read_credit(
    row: &rusqlite::Row<'_>,
    number: usize,
    file: usize,
) -> rusqlite::Result<Option<Credit>> {
    Ok(match row.get::<_, Option<i64>>(number)? {
        Some(number) => Some(Credit::Message(unsigned(number))),
        None => row.get::<_, Option<String>>(file)?.map(Credit::File),
    })
}

fn credit(credit: &Option<Credit>) -> (Option<i64>, Option<&str>) {
    match credit {
        Some(Credit::Message(number)) => (Some(ordered(*number)), None),
        Some(Credit::File(file)) => (None, Some(file)),
        None => (None, None),
    }
}

/// A stored version, or none when it is damaged. Compression carries a
/// checksum, so a body that decodes is whole even if the rank beside it isn't.
/// Every deletion is the same version and needs no body.
pub(super) fn sound_version(
    r: &rusqlite::Row<'_>,
    id: &str,
    key: usize,
    body: usize,
) -> rusqlite::Result<Option<(Version, usize)>> {
    if matches!(r.get_ref(key)?, ValueRef::Null) {
        return Ok(None);
    }
    match blob(r, body).and_then(version) {
        Ok(found) if found.0.id() == id => return Ok(Some(found)),
        Err(rusqlite::Error::SqliteFailure(code, message)) => {
            return Err(rusqlite::Error::SqliteFailure(code, message));
        }
        _ => {}
    }
    if stored_rank(r, key) == Some(Rank::DELETED) {
        return Ok(Some((Version::deleted(id.to_owned()), 0)));
    }
    if first_report("damaged version", id) {
        tracing::warn!(
            global_id = id,
            "ck-mc: shared memories: a stored version is damaged; treating it as missing"
        );
    }
    Ok(None)
}

fn stored_rank(r: &rusqlite::Row<'_>, key: usize) -> Option<Rank> {
    r.get::<_, [u8; 64]>(key).ok().map(Rank::from_sortable)
}

/// The ids of damaged versions, for a check that reads all of them.
pub fn damaged_versions(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT id, shared_rank, shared_body, private_rank, private_body FROM shared_rows",
    )?;
    let mut rows = statement.query([])?;
    let mut damaged = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        for (key, body) in [(1, 2), (3, 4)] {
            let missing = !matches!(row.get_ref(key)?, ValueRef::Null)
                && stored_rank(row, key) != Some(Rank::DELETED)
                && blob(row, body)
                    .and_then(version)
                    .map_or(true, |(found, _)| found.id() != id);
            if missing {
                damaged.push(id);
                break;
            }
        }
    }
    Ok(damaged)
}

/// The version shown here is damaged: what is still known of it.
struct Lost {
    rank: Option<Rank>,
    private: bool,
}

const ROW: &str = "SELECT shared_rank, shared_body, credit_number, credit_file, private_rank, private_body, changed
         FROM shared_rows WHERE id = ?1";

pub(crate) fn get_row(conn: &Connection, id: &str) -> rusqlite::Result<Row> {
    load_row(conn, ROW, id)
}

pub(super) fn load_row(conn: &Connection, sql: &str, id: &str) -> rusqlite::Result<Row> {
    Ok(stored(conn, sql, id)?.0)
}

fn stored(conn: &Connection, sql: &str, id: &str) -> rusqlite::Result<(Row, Option<Lost>)> {
    Ok(conn
        .prepare_cached(sql)?
        .query_row([id], |r| {
            let shared = sound_version(r, id, 0, 1)?.map(|(version, _)| version);
            let private = sound_version(r, id, 4, 5)?.map(|(version, _)| version);
            let has = |key: usize| r.get_ref(key).map(|value| value != ValueRef::Null);
            let lost = if has(4)? {
                private.is_none().then(|| Lost {
                    rank: stored_rank(r, 4),
                    private: true,
                })
            } else {
                (has(0)? && shared.is_none()).then(|| Lost {
                    rank: stored_rank(r, 0),
                    private: false,
                })
            };
            let row = Row {
                // Without the version there is nothing the credit speaks for.
                credit: if shared.is_some() {
                    read_credit(r, 2, 3)?
                } else {
                    None
                },
                shared,
                private,
                changed_at: unsigned(r.get(6)?),
            };
            Ok((row, lost))
        })
        .optional()?
        .unwrap_or_default())
}

/// Whether the hub may hold a version of this row, even if the copy here is
/// damaged. A deletion then has to reach the other computers.
pub(crate) fn was_shared(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM shared_rows WHERE id = ?1 AND shared_rank IS NOT NULL)",
    )?
    .query_row([id], |r| r.get(0))
}

/// The row to compare or build on. If the version shown here is damaged, build
/// one from the tables, which still show it, just below its rank: the whole
/// one wins wherever it exists, an older one doesn't.
pub(crate) fn mended_row(conn: &Connection, id: &str, change: &mut u64) -> rusqlite::Result<Row> {
    let (before, lost) = stored(conn, ROW, id)?;
    let Some(lost) = lost else {
        return Ok(before);
    };
    // The tables never showed a version this release cannot display.
    let source: Option<(String, i64)> = conn
        .prepare_cached(
            "SELECT i.kind, i.local_id FROM replica_ids i JOIN shared_rows s ON s.id = i.global_id
              WHERE i.global_id = ?1 AND i.local_id IS NOT NULL
                AND s.undisplayed_rank IS NOT COALESCE(s.private_rank, s.shared_rank)",
        )?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((kind, local)) = source else {
        return Ok(before);
    };
    let fields = match crate::shared_changes::build_body(conn, &kind, local, None) {
        Err(error) if unreadable(&error) => None,
        body => body?,
    };
    let Some(fields) = fields else {
        return Ok(before);
    };
    let content = Content::Body { fields };
    let rank = lost.rank.unwrap_or_default();
    let rank = Rank {
        last: Stamp::from_packed(rank.last.packed().saturating_sub(1)),
        tie: super::change_over::digest(&content)?,
        ..rank
    };
    let Some(version) = Version::new(id.to_owned(), rank, content) else {
        return Ok(before);
    };
    let mut row = before.clone();
    if lost.private {
        row.local(version, false);
    } else {
        row.merge(version, None);
    }
    *change = write_row(conn, id, &before, &mut row, *change)?;
    Ok(row)
}

pub(crate) fn write_row(
    conn: &Connection,
    id: &str,
    before: &Row,
    row: &mut Row,
    mut change: u64,
) -> rusqlite::Result<u64> {
    if before == row {
        return Ok(change);
    }
    let (number, file) = credit(&row.credit);
    let shared = row.shared.as_ref().map(Version::rank);
    if shared != before.shared.as_ref().map(Version::rank) {
        change = change.checked_add(1).ok_or(rusqlite::Error::InvalidQuery)?;
        row.changed_at = change;
    }
    let write = || {
        conn.prepare_cached(
        "INSERT INTO shared_rows(id, shared_rank, shared_body, credit_number, credit_file, private_rank, private_body, changed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET shared_rank = excluded.shared_rank, shared_body = excluded.shared_body,
             credit_number = excluded.credit_number, credit_file = excluded.credit_file,
              private_rank = excluded.private_rank, private_body = excluded.private_body, changed = excluded.changed,
              received_rank = CASE WHEN excluded.shared_rank IS shared_rows.shared_rank THEN received_rank END",
    )?.execute(params![
        id, shared.map(|rank| rank.to_sortable()), row.shared.as_ref().map(freeze).transpose()?,
        number, file, row.private.as_ref().map(|v| v.rank().to_sortable()),
        row.private.as_ref().map(freeze).transpose()?, ordered(row.changed_at),
    ])
    };
    // A damaged version is missing from `before`, but may hold readable text.
    let hides_damage = row
        .winner()
        .is_some_and(|winner| winner.content().is_deleted())
        && conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM shared_rows WHERE id = ?1
                    AND ((shared_body IS NOT NULL AND ?2) OR (private_body IS NOT NULL AND ?3)))",
            )?
            .query_row(
                params![id, before.shared.is_none(), before.private.is_none()],
                |r| r.get::<_, bool>(0),
            )?;
    // Both settling a local delete and merging a remote one can replace
    // compressed text. A tombstone that does not replace a body needs no PRAGMA.
    let erased = hides_damage
        || row
            .winner()
            .is_some_and(|winner| winner.content().is_deleted())
            && [
                (&before.shared, &row.shared),
                (&before.private, &row.private),
            ]
            .into_iter()
            .any(|(old, new)| {
                old != new
                    && old
                        .as_ref()
                        .is_some_and(|version| matches!(version.content(), Content::Body { .. }))
            });
    if erased {
        super::overwriting(conn, write)?;
        super::erasure::invalidate_publication(conn)?;
    } else {
        write()?;
    }
    Ok(change)
}

pub(super) fn note_received(conn: &Connection, before: &Row, row: &Row) -> rusqlite::Result<()> {
    let Some(version) = &row.shared else {
        return Ok(());
    };
    let rank = Some(version.rank());
    if before.shared.as_ref().map(Version::rank) != rank
        && before.private.as_ref().map(Version::rank) != rank
    {
        conn.prepare_cached("UPDATE shared_rows SET received_rank = ?2 WHERE id = ?1")?
            .execute(params![version.id(), version.rank().to_sortable()])?;
    }
    Ok(())
}

pub(super) const CARRIED_COLUMNS: &str =
    "message_id, number, body, since, extra, opened, credit_number, credit_file";

pub(super) fn carried(r: &rusqlite::Row<'_>) -> rusqlite::Result<RememberedMessage> {
    Ok(RememberedMessage {
        message: Carried {
            id: r.get(0)?,
            number: unsigned(r.get(1)?),
            bytes: r.get(2)?,
            since: r.get(3)?,
            extra: decode(blob(r, 4)?)?,
        },
        opened: r.get(5)?,
        source: read_credit(r, 6, 7)?,
    })
}

pub(super) fn settle(conn: &Connection, digest: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM shared_receipts WHERE digest = ?1")?
        .execute([digest])?;
    conn.prepare_cached("INSERT INTO shared_receipts(digest) VALUES (?1)")?
        .execute([digest])?;
    conn.prepare_cached(
        "DELETE FROM shared_receipts WHERE sequence <=
         (SELECT sequence FROM shared_receipts ORDER BY sequence DESC LIMIT 1 OFFSET 1000)",
    )?
    .execute([])?;
    Ok(())
}

pub(super) fn opened(conn: &Connection, digest: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM shared_receipts WHERE digest = ?1)
             OR EXISTS(SELECT 1 FROM shared_carried WHERE digest = ?1 AND opened = 1)",
    )?
    .query_row([digest], |r| r.get(0))
}

pub(super) fn remember_carried(
    conn: &Connection,
    mut entry: RememberedMessage,
) -> rusqlite::Result<()> {
    let digest = entry.message.digest();
    if let Some((since, source)) = conn
        .prepare_cached(
            "SELECT since, credit_number, credit_file FROM shared_carried WHERE digest = ?1",
        )?
        .query_row([&digest], |r| {
            Ok((r.get::<_, i64>(0)?, read_credit(r, 1, 2)?))
        })
        .optional()?
    {
        entry.message.since = entry.message.since.min(since);
        if entry.source.is_none() {
            entry.source = source;
        }
    }
    entry.opened |= opened(conn, &digest)?;
    if entry.opened {
        settle(conn, &digest)?;
    }
    let (number, file) = credit(&entry.source);
    conn.prepare_cached(
        "INSERT INTO shared_carried(digest, message_id, number, body, since, extra, opened, credit_number, credit_file)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(digest) DO UPDATE SET message_id = excluded.message_id, number = excluded.number,
             body = excluded.body, since = excluded.since, extra = excluded.extra, opened = excluded.opened,
             credit_number = excluded.credit_number, credit_file = excluded.credit_file",
    )?.execute(params![
        digest, entry.message.id, ordered(entry.message.number), entry.message.bytes, entry.message.since,
        encode(&entry.message.extra)?, entry.opened, number, file,
    ])?;
    Ok(())
}
