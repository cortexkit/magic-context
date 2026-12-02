use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};

use crate::context_db::{
    compartment_row, ContextDb, StoredCompartment, COMPARTMENT_COLUMNS, CONTEXT_BUSY_TIMEOUT,
};
use crate::store::{bind_unsigned, read_optional_unsigned, read_unsigned};

use super::input::{fingerprint, input_piece, join_piece, writer_input};

/// A closed stretch and any text the writer has committed to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HistoryStretch {
    pub stretch_index: i64,
    pub first_sequence: i64,
    pub last_sequence: i64,
    pub first_message: i64,
    pub last_message: i64,
    pub members: usize,
    pub input_tokens: u64,
    pub input_fingerprint: String,
    pub created_at: i64,
    pub attempts: i64,
    pub forms: [Option<String>; 4],
    pub form_tokens: [Option<u64>; 4],
    pub model: Option<String>,
    pub written_at: Option<i64>,
    pub next_attempt_at: Option<i64>,
}

impl HistoryStretch {
    pub(crate) fn matches_input(&self, summaries: &[StoredCompartment]) -> bool {
        let start = summaries.partition_point(|row| row.sequence < self.first_sequence);
        let end = summaries.partition_point(|row| row.sequence <= self.last_sequence);
        summaries
            .get(start..end)
            .is_some_and(|rows| fingerprint(&writer_input(rows)) == self.input_fingerprint)
    }

    pub(crate) fn has_text(&self) -> bool {
        self.forms[3].is_some() && self.forms[..3].iter().any(Option::is_some)
    }

    /// A retry time on a printable text belongs to its pending replacement,
    /// not to the text the session can already read.
    pub(crate) fn rewrite_pending(&self) -> bool {
        self.has_text() && self.next_attempt_at.is_some()
    }
}

pub(crate) fn stale_suffix<'a>(
    stretches: &'a [HistoryStretch],
    summaries: &[StoredCompartment],
) -> &'a [HistoryStretch] {
    let first = stretches
        .iter()
        .position(|stretch| !stretch.matches_input(summaries));
    &stretches[first.unwrap_or(stretches.len())..]
}

pub(crate) const DELETE_STRETCH_SUFFIX: &str =
    "DELETE FROM history_stretches WHERE session_id = ?1 AND harness = ?2 AND stretch_index >= ?3";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Anchor {
    pub stretch_index: i64,
    pub last_sequence: i64,
    pub input_fingerprint: String,
}

pub(super) struct Cut {
    pub anchor: Anchor,
    pub first_sequence: i64,
    pub first_message: i64,
    pub last_message: i64,
    pub members: usize,
    pub input_tokens: u64,
    pub created_at: i64,
}

impl ContextDb {
    /// Read a session's closed stretches, oldest first.
    pub(crate) fn history_stretches(
        &self,
        harness: &str,
        session: &str,
    ) -> Result<Vec<HistoryStretch>, String> {
        self.with_connection(|conn| stretches(conn, harness, session))
            .map_err(|error| error.to_string())
    }

    /// Read the uncut tail without borrowing the shared writer connection.
    /// Both statements are autocommit; insertion checks that they still describe
    /// the same tail after counting has finished.
    pub(super) fn history_cut_tail(
        &self,
        harness: &str,
        session: &str,
    ) -> Result<(Option<Anchor>, Vec<StoredCompartment>), String> {
        let read = || {
            let conn = read_connection(self)?;
            let anchor = last_anchor(&conn, harness, session)?;
            let rows = match tail_start(anchor.as_ref()) {
                Some(first) => summaries(&conn, harness, session, first, i64::MAX)?,
                None => Vec::new(),
            };
            Ok::<_, rusqlite::Error>((anchor, rows))
        };
        read().map_err(|error| error.to_string())
    }

    pub(super) fn insert_history_cut(
        &self,
        harness: &str,
        session: &str,
        previous: Option<&Anchor>,
        cut: &Cut,
        closing: (i64, &str),
    ) -> Result<bool, String> {
        self.with_connection(|conn| -> rusqlite::Result<bool> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let actual = last_anchor(&tx, harness, session)?;
            if actual.as_ref() != previous {
                return Ok(false);
            }
            let Some(first) = tail_start(previous) else {
                return Ok(false);
            };
            let members = summaries(&tx, harness, session, first, cut.anchor.last_sequence)?;
            let mut input = String::new();
            let mut considered = members.iter().filter_map(|row| {
                let piece = input_piece(row)?;
                join_piece(&mut input, &piece);
                Some(row.sequence)
            });
            let first = considered.next();
            let (count, last) = considered
                .fold((usize::from(first.is_some()), first), |(n, _), seq| {
                    (n + 1, Some(seq))
                });
            if count != cut.members
                || first != Some(cut.first_sequence)
                || last != Some(cut.anchor.last_sequence)
                || fingerprint(&input) != cut.anchor.input_fingerprint
            {
                return Ok(false);
            }
            let Some(closer) =
                first_considered_after(&tx, harness, session, cut.anchor.last_sequence)?
            else {
                return Ok(false);
            };
            if closer.0 != closing.0 || fingerprint(&closer.1) != closing.1 {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO history_stretches (session_id, harness, stretch_index,
                     first_sequence, last_sequence, first_message, last_message,
                     members, input_tokens, input_fingerprint, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    session,
                    harness,
                    cut.anchor.stretch_index,
                    cut.first_sequence,
                    cut.anchor.last_sequence,
                    cut.first_message,
                    cut.last_message,
                    bind_unsigned(cut.members)?,
                    bind_unsigned(cut.input_tokens)?,
                    cut.anchor.input_fingerprint,
                    cut.created_at
                ],
            )?;
            tx.commit()?;
            Ok(true)
        })
        .map_err(|error| error.to_string())
    }

    /// Delete the suffix starting at the first stretch with stale input.
    /// A failed snapshot read causes no deletion, including when the failure
    /// is later than a mismatch. The writer can cut from there again.
    pub(crate) fn guard_history_stretch_fingerprints(
        &self,
        harness: &str,
        session: &str,
    ) -> Result<bool, String> {
        let check = || {
            let mut conn = read_connection(self)?;
            let tx = conn.transaction()?;
            let stretches = stretches(&tx, harness, session)?;
            let (Some(first), Some(last)) = (stretches.first(), stretches.last()) else {
                return Ok(false);
            };
            let summaries = summaries(
                &tx,
                harness,
                session,
                first.first_sequence,
                last.last_sequence,
            )?;
            tx.commit()?;
            let mismatch = stale_suffix(&stretches, &summaries).first();
            match mismatch {
                Some(stretch) => self.discard_stale_history_stretches(harness, session, stretch),
                None => Ok(false),
            }
        };
        check().map_err(|error| error.to_string())
    }

    pub(super) fn discard_stale_history_stretches(
        &self,
        harness: &str,
        session: &str,
        stretch: &HistoryStretch,
    ) -> rusqlite::Result<bool> {
        self.with_connection(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // The guard may have raced with a revert and re-cut. Only delete
            // when the same cut is still stored and its current input still differs.
            let same = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM history_stretches
                  WHERE session_id = ?1 AND harness = ?2 AND stretch_index = ?3
                    AND first_sequence = ?4 AND last_sequence = ?5 AND input_fingerprint = ?6)",
                params![
                    session,
                    harness,
                    stretch.stretch_index,
                    stretch.first_sequence,
                    stretch.last_sequence,
                    stretch.input_fingerprint
                ],
                |row| row.get::<_, bool>(0),
            )?;
            if !same {
                return Ok(false);
            }
            let members = summaries(
                &tx,
                harness,
                session,
                stretch.first_sequence,
                stretch.last_sequence,
            )?;
            if fingerprint(&writer_input(&members)) == stretch.input_fingerprint {
                return Ok(false);
            }
            tx.execute(
                DELETE_STRETCH_SUFFIX,
                params![session, harness, stretch.stretch_index],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }
}

fn read_connection(db: &ContextDb) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        &db.path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)?;
    Ok(conn)
}

fn tail_start(previous: Option<&Anchor>) -> Option<i64> {
    previous.map_or(Some(i64::MIN), |anchor| anchor.last_sequence.checked_add(1))
}

fn last_anchor(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Option<Anchor>> {
    conn.prepare_cached(
        "SELECT stretch_index, last_sequence, input_fingerprint FROM history_stretches
          WHERE session_id = ?1 AND harness = ?2 ORDER BY stretch_index DESC LIMIT 1",
    )?
    .query_row(params![session, harness], |row| {
        Ok(Anchor {
            stretch_index: row.get(0)?,
            last_sequence: row.get(1)?,
            input_fingerprint: row.get(2)?,
        })
    })
    .optional()
}

pub(crate) fn stretches(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Vec<HistoryStretch>> {
    let mut stmt = conn.prepare_cached(
        "SELECT stretch_index, first_sequence, last_sequence, first_message, last_message,
                members, input_tokens, input_fingerprint, created_at, attempts, p1, p2, p3, p4,
                p1_tokens, p2_tokens, p3_tokens, p4_tokens, model, written_at, next_attempt_at
           FROM history_stretches WHERE session_id = ?1 AND harness = ?2 ORDER BY stretch_index",
    )?;
    let rows = stmt.query_map(params![session, harness], |row| {
        Ok(HistoryStretch {
            stretch_index: row.get(0)?,
            first_sequence: row.get(1)?,
            last_sequence: row.get(2)?,
            first_message: row.get(3)?,
            last_message: row.get(4)?,
            members: read_unsigned(row, 5)?,
            input_tokens: read_unsigned(row, 6)?,
            input_fingerprint: row.get(7)?,
            created_at: row.get(8)?,
            attempts: row.get(9)?,
            forms: [row.get(10)?, row.get(11)?, row.get(12)?, row.get(13)?],
            form_tokens: [
                read_optional_unsigned(row, 14)?,
                read_optional_unsigned(row, 15)?,
                read_optional_unsigned(row, 16)?,
                read_optional_unsigned(row, 17)?,
            ],
            model: row.get(18)?,
            written_at: row.get(19)?,
            next_attempt_at: row.get(20)?,
        })
    })?;
    rows.collect()
}

fn summary_range(conn: &Connection) -> rusqlite::Result<rusqlite::CachedStatement<'_>> {
    conn.prepare_cached(&format!(
        "SELECT {COMPARTMENT_COLUMNS} FROM compartments
          WHERE session_id = ?1 AND harness = ?2 AND sequence BETWEEN ?3 AND ?4 ORDER BY sequence",
    ))
}

pub(crate) fn summaries(
    conn: &Connection,
    harness: &str,
    session: &str,
    first: i64,
    last: i64,
) -> rusqlite::Result<Vec<StoredCompartment>> {
    let mut stmt = summary_range(conn)?;
    let rows = stmt.query_map(params![session, harness, first, last], compartment_row)?;
    rows.collect()
}

fn first_considered_after(
    conn: &Connection,
    harness: &str,
    session: &str,
    sequence: i64,
) -> rusqlite::Result<Option<(i64, String)>> {
    let Some(first) = sequence.checked_add(1) else {
        return Ok(None);
    };
    let mut stmt = summary_range(conn)?;
    for row in stmt.query_map(params![session, harness, first, i64::MAX], compartment_row)? {
        let row = row?;
        if let Some(piece) = input_piece(&row) {
            return Ok(Some((row.sequence, piece)));
        }
    }
    Ok(None)
}
