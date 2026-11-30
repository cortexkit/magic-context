use rusqlite::{named_params, OptionalExtension, TransactionBehavior};

use crate::context_db::ContextDb;
use crate::store::bind_unsigned;

use super::super::HistoryStretch;
use super::child::{Text, WriteOutcome};

const FIRST_RETRY_MS: i64 = 5 * 60 * 1_000;
const MAX_RETRY_MS: i64 = 6 * 60 * 60 * 1_000;
/// A write that never reached a model for a passing reason (no account, no
/// route, the runner refused it, an unconfirmed send) is not a failed
/// attempt. A prompt over the window of every route is the exception: it is
/// charged as a failed attempt. An uncharged write's retry waits
/// this long at first and doubles while the writer keeps failing to deliver,
/// up to [`MAX_UNDELIVERED_RETRY_MS`], so an outage does not cost a
/// selection and a send every five minutes for hours.
pub(crate) const FIRST_UNDELIVERED_RETRY_MS: i64 = FIRST_RETRY_MS;
pub(crate) const MAX_UNDELIVERED_RETRY_MS: i64 = 60 * 60 * 1_000;

pub(super) enum Selection<'a> {
    Empty,
    Wait(i64),
    Due(&'a HistoryStretch),
}

pub(super) fn oldest_owed(run: &[HistoryStretch], now: i64) -> Selection<'_> {
    // First writes fill gaps in the printable history. Even a first write
    // in backoff takes priority over replacing a text the session can read.
    let oldest = run
        .iter()
        .find(|stretch| !stretch.has_text())
        .or_else(|| run.iter().find(|stretch| stretch.rewrite_pending()));
    match oldest {
        None => Selection::Empty,
        Some(stretch) => match stretch.next_attempt_at {
            Some(at) if at > now => Selection::Wait(at),
            _ => Selection::Due(stretch),
        },
    }
}

/// Store a write's result on the row it was written for, retrying a write
/// that never reached a model after the first wait. False when that row is
/// gone, was cut again over different input, or no longer owes a text.
#[cfg(any(unix, test))]
pub(crate) fn commit(
    db: &ContextDb,
    harness: &str,
    session: &str,
    sent: &HistoryStretch,
    outcome: &WriteOutcome,
    now: i64,
) -> rusqlite::Result<bool> {
    save(
        db,
        harness,
        session,
        sent,
        outcome,
        now,
        FIRST_UNDELIVERED_RETRY_MS,
    )
}

/// Store a write's result, with `undelivered_retry_ms` as the wait before retrying a
/// write that never reached a model ([`WriteOutcome::NotAnAttempt`]).
pub(crate) fn save(
    db: &ContextDb,
    harness: &str,
    session: &str,
    sent: &HistoryStretch,
    outcome: &WriteOutcome,
    now: i64,
    undelivered_retry_ms: i64,
) -> rusqlite::Result<bool> {
    // The same borders can be re-cut after an edit. Only a matching input
    // (including an identical re-cut) can take this result. A replacement
    // clears the mark, so a late result cannot change the new text or retry it.
    // Startup marks rows before any session writer can start. An interrupted
    // write keeps no send or result to resume after the module restarts.
    db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored = tx
            .query_row(
                "SELECT rowid, p1, p2, p3, p4, next_attempt_at FROM history_stretches
                 WHERE session_id = :session AND harness = :harness
                   AND stretch_index = :index AND first_sequence = :first
                   AND last_sequence = :last AND input_fingerprint = :input",
                named_params! {
                    ":session": session, ":harness": harness, ":index": sent.stretch_index,
                    ":first": sent.first_sequence, ":last": sent.last_sequence,
                    ":input": sent.input_fingerprint,
                },
                |row| {
                    let forms = [row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?];
                    Ok((
                        row.get::<_, i64>(0)?,
                        HistoryStretch {
                            forms,
                            next_attempt_at: row.get(5)?,
                            ..HistoryStretch::default()
                        },
                    ))
                },
            )
            .optional()?;
        let Some((rowid, _)) =
            stored.filter(|(_, stored)| !stored.has_text() || stored.rewrite_pending())
        else {
            return Ok(false);
        };
        let changed = match outcome {
            WriteOutcome::Written(Text {
                forms,
                form_tokens,
                model,
            }) => tx.execute(
                "UPDATE history_stretches SET p1 = :p1, p2 = :p2, p3 = :p3, p4 = :p4,
                    p1_tokens = :t1, p2_tokens = :t2, p3_tokens = :t3, p4_tokens = :t4,
                    model = :model, written_at = :now, attempts = 0, next_attempt_at = NULL
                 WHERE rowid = :rowid",
                named_params! {
                    ":rowid": rowid,
                    ":p1": forms[0], ":p2": forms[1], ":p3": forms[2], ":p4": forms[3],
                    ":t1": form_tokens[0].map(bind_unsigned).transpose()?,
                    ":t2": form_tokens[1].map(bind_unsigned).transpose()?,
                    ":t3": form_tokens[2].map(bind_unsigned).transpose()?,
                    ":t4": form_tokens[3].map(bind_unsigned).transpose()?,
                    ":model": model, ":now": now,
                },
            )?,
            outcome => {
                let failed = matches!(outcome, WriteOutcome::FailedAttempt);
                // Use the stored attempt count, not the count at send time: an
                // identical re-cut may accept the result on a freshly cut row.
                tx.execute(
                    "UPDATE history_stretches SET attempts = attempts + :failed,
                        next_attempt_at = :now + CASE WHEN :failed = 0 THEN :undelivered_retry
                        ELSE MIN(:first_retry << MIN(MAX(attempts, 0), 7), :max_retry) END
                     WHERE rowid = :rowid",
                    named_params! {
                        ":rowid": rowid, ":failed": failed, ":now": now,
                        ":undelivered_retry": undelivered_retry_ms,
                        ":first_retry": FIRST_RETRY_MS, ":max_retry": MAX_RETRY_MS,
                    },
                )?
            }
        };
        tx.commit()?;
        Ok(changed != 0)
    })
}
