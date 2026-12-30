use mc_share::store::{MailboxLog, ReadEntry};
use rusqlite::{params, Connection};

use super::{ordered, size, unsigned};

// Kinds 0 and 1 address individual messages and compact summaries of 256
// consecutive numbers. Gaps need no rows. At most the two partial edge
// blocks require scanning message entries, regardless of mailbox length.
const MASK: u64 = 255;
const ENTRY: i64 = 0;
const BLOCK: i64 = 1;

pub(super) const AGGREGATE: &str = "SELECT coalesce(sum(bytes), 0), min(key_epoch)
    FROM shared_mailbox_log WHERE kind = ?1 AND number BETWEEN ?2 AND ?3";
pub(super) const REVERSE: &str = "SELECT number, bytes FROM shared_mailbox_log
    WHERE kind = ?1 AND number BETWEEN ?2 AND ?3 ORDER BY number DESC";

fn refresh(conn: &Connection, start: u64) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM shared_mailbox_log WHERE kind = 1 AND number = ?1")?
        .execute([ordered(start)])?;
    conn.prepare_cached(
        "INSERT INTO shared_mailbox_log(kind, number, bytes, key_epoch)
         SELECT 1, ?1, sum(bytes), min(key_epoch) FROM shared_mailbox_log
         WHERE kind = 0 AND number BETWEEN ?1 AND ?2 HAVING count(*) > 0",
    )?
    .execute(params![ordered(start), ordered(start | MASK)])?;
    Ok(())
}

pub(super) fn insert(conn: &Connection, number: u64, entry: ReadEntry) -> rusqlite::Result<()> {
    let bytes = i64::try_from(entry.bytes).map_err(|_| rusqlite::Error::InvalidQuery)?;
    conn.prepare_cached(
        "INSERT INTO shared_mailbox_log(kind, number, bytes, key_epoch) VALUES (0, ?1, ?2, ?3)
         ON CONFLICT(kind, number) DO UPDATE SET bytes = excluded.bytes, key_epoch = excluded.key_epoch",
    )?.execute(params![ordered(number), bytes, entry.key_epoch.map(ordered)])?;
    refresh(conn, number & !MASK)
}

pub(super) fn clear(conn: &Connection) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM shared_mailbox_log")?
        .execute([])?;
    Ok(())
}

pub(super) fn prune(conn: &Connection, first: u64) -> rusqlite::Result<()> {
    let removed = conn
        .prepare_cached("DELETE FROM shared_mailbox_log WHERE kind = 0 AND number < ?1")?
        .execute([ordered(first)])?;
    if removed > 0 {
        let boundary = first & !MASK;
        conn.prepare_cached("DELETE FROM shared_mailbox_log WHERE kind = 1 AND number < ?1")?
            .execute([ordered(boundary)])?;
        if first != boundary {
            refresh(conn, boundary)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Span {
    kind: i64,
    first: u64,
    last: u64,
}

fn span(first: u64, last: u64, kind: i64) -> Option<Span> {
    (first <= last).then_some(Span { kind, first, last })
}

/// Divide an inclusive number range into two message edges and whole blocks.
/// Return from newest to oldest for the backwards retention sum.
fn spans(first: u64, last: u64) -> [Option<Span>; 3] {
    let first_block = first & !MASK;
    let last_block = last & !MASK;
    if first_block == last_block {
        return [span(first, last, ENTRY), None, None];
    }
    let low = if first == first_block {
        None
    } else {
        span(first, first | MASK, ENTRY)
    };
    let high = if last == (last | MASK) {
        None
    } else {
        span(last_block, last, ENTRY)
    };
    let low_block = if low.is_some() {
        (first | MASK) + 1
    } else {
        first_block
    };
    let high_block = if high.is_some() {
        last_block - (MASK + 1)
    } else {
        last_block
    };
    [high, span(low_block, high_block, BLOCK), low]
}

pub(super) fn read(
    conn: &Connection,
    first: u64,
    at: u64,
    retain: usize,
) -> rusqlite::Result<MailboxLog> {
    let mut result = MailboxLog::default();
    for range in spans(first.max(at.saturating_add(1)), u64::MAX)
        .into_iter()
        .flatten()
    {
        let (bytes, epoch) = conn.prepare_cached(AGGREGATE)?.query_row(
            params![range.kind, ordered(range.first), ordered(range.last)],
            |r| Ok((size(r, 0)?, r.get::<_, Option<i64>>(1)?.map(unsigned))),
        )?;
        result.suffix_bytes += bytes;
        result.suffix_key = result.suffix_key.into_iter().chain(epoch).min();
    }
    if first <= at {
        let mut left = retain;
        if retain == 0 {
            result.retain_from = conn
                .prepare_cached(
                    "SELECT max(number) FROM shared_mailbox_log
                WHERE kind = 0 AND number BETWEEN ?1 AND ?2",
                )?
                .query_row(params![ordered(first), ordered(at)], |r| {
                    Ok(r.get::<_, Option<i64>>(0)?.map(unsigned))
                })?;
            return Ok(result);
        }
        for range in spans(first, at).into_iter().flatten() {
            if let Some(number) = walk(conn, range, &mut left)? {
                result.retain_from = Some(number);
                break;
            }
        }
    }
    Ok(result)
}

fn walk(conn: &Connection, range: Span, left: &mut usize) -> rusqlite::Result<Option<u64>> {
    let mut statement = conn.prepare_cached(REVERSE)?;
    let mut rows = statement.query(params![
        range.kind,
        ordered(range.first),
        ordered(range.last)
    ])?;
    while let Some(row) = rows.next()? {
        let bytes = size(row, 1)?;
        if bytes < *left {
            *left -= bytes;
        } else {
            let number = unsigned(row.get(0)?);
            if range.kind == ENTRY {
                return Ok(Some(number));
            }
            return walk(
                conn,
                Span {
                    kind: ENTRY,
                    first: number,
                    last: number | MASK,
                },
                left,
            );
        }
    }
    Ok(None)
}
