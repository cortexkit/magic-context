use rusqlite::{named_params, OptionalExtension, TransactionBehavior};

use crate::context_db::ContextDb;
use mc_base::storage_values::bind_unsigned;

use super::super::HistoryStretch;
use super::child::{Text, WriteOutcome};

const FIRST_RETRY_MS: i64 = 5 * 60 * 1_000;
const MAX_RETRY_MS: i64 = 6 * 60 * 60 * 1_000;
const REWRITE_ATTEMPT_LIMIT: i64 = 6;
/// A write that never reached a model for a passing reason (no account, no
/// route, the runner refused it, an unconfirmed send) is not a failed
/// attempt. A prompt over the window of every route is the exception: it is
/// charged as a failed attempt. An uncharged write's retry waits
/// this long at first and doubles while the writer keeps failing to deliver,
/// up to [`MAX_UNDELIVERED_RETRY_MS`], so an outage does not cost a
/// selection and a send every five minutes for hours.
pub const FIRST_UNDELIVERED_RETRY_MS: i64 = FIRST_RETRY_MS;
pub const MAX_UNDELIVERED_RETRY_MS: i64 = 60 * 60 * 1_000;

pub enum Selection<'a> {
    Empty,
    Wait(i64),
    Due(&'a HistoryStretch),
}

pub fn oldest_owed(run: &[HistoryStretch], now: i64, allow_rewrites: bool) -> Selection<'_> {
    // First writes fill gaps in the printable history. Even a first write
    // in backoff takes priority over replacing a text the session can read.
    if let Some(stretch) = run.iter().find(|stretch| !stretch.has_text()) {
        return match stretch.next_attempt_at {
            Some(at) if at > now => Selection::Wait(at),
            _ => Selection::Due(stretch),
        };
    }
    if !allow_rewrites {
        return Selection::Empty;
    }
    // Rewrites fill no gaps. Pick the oldest ready one, or sleep until the
    // earliest deadline if every marked row is still in backoff.
    let mut next = None;
    for stretch in run {
        if let Some(at) = stretch.next_attempt_at {
            if at <= now {
                return Selection::Due(stretch);
            }
            next = Some(next.map_or(at, |next: i64| next.min(at)));
        }
    }
    next.map_or(Selection::Empty, Selection::Wait)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saved {
    Refused,
    FirstWrite,
    Rewrite,
}

/// Store a write's result on the row it was written for, retrying a write
/// that never reached a model after the first wait. False when that row is
/// gone, now covers different summaries (its input fingerprint changed), or
/// no longer owes a text.
#[cfg(any(unix, test))]
pub fn commit(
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
    .map(|saved| saved != Saved::Refused)
}

/// Store a write's result, with `undelivered_retry_ms` as the wait before retrying a
/// write that never reached a model ([`WriteOutcome::NotAnAttempt`]).
pub fn save(
    db: &ContextDb,
    harness: &str,
    session: &str,
    sent: &HistoryStretch,
    outcome: &WriteOutcome,
    now: i64,
    undelivered_retry_ms: i64,
) -> rusqlite::Result<Saved> {
    // A stretch with the same first and last summary can be built again from
    // edited summaries. Only a row whose input fingerprint matches the one
    // this write was sent for takes the result. Storing a text clears the
    // row's rewrite-pending state (`next_attempt_at`), so a second, late
    // result for the same row cannot replace the new text or retry it.
    // Startup marks rows before any session writer can start. An interrupted
    // write keeps no send or result to resume after the module restarts.
    let (saved, exhausted) = db.with_connection(|conn| -> rusqlite::Result<_> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored = tx
            .query_row(
                "SELECT rowid, p1, p2, p3, p4, next_attempt_at, attempts FROM history_stretches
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
                            attempts: row.get(6)?,
                            ..HistoryStretch::default()
                        },
                    ))
                },
            )
            .optional()?;
        let Some((rowid, stored)) = stored else {
            return Ok((Saved::Refused, None));
        };
        let saved = if !stored.has_text() {
            Saved::FirstWrite
        } else if db.stretch_rewrites_allowed() && stored.rewrite_pending() {
            Saved::Rewrite
        } else {
            return Ok((Saved::Refused, None));
        };
        let attempts = stored.attempts.saturating_add(1);
        let exhausted = (saved == Saved::Rewrite
            && outcome.charge_attempt()
            && attempts >= REWRITE_ATTEMPT_LIMIT)
            .then_some((sent.stretch_index, attempts));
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
            _ if exhausted.is_some() => tx.execute(
                "UPDATE history_stretches SET attempts = 0, next_attempt_at = NULL WHERE rowid = ?1",
                [rowid],
            )?,
            WriteOutcome::PlacementHold { until_ms } => tx.execute(
                "UPDATE history_stretches SET next_attempt_at = :until WHERE rowid = :rowid",
                named_params! {
                    ":rowid": rowid, ":until": until_ms,
                },
            )?,
            outcome => {
                let failed = outcome.charge_attempt();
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
        if changed == 0 {
            Ok((Saved::Refused, None))
        } else {
            Ok((saved, exhausted))
        }
    })?;
    if let Some((stretch_index, attempts)) =
        exhausted.filter(|_| !matches!(outcome, WriteOutcome::Stopped { .. }))
    {
        tracing::warn!(target: "mc_module::summary::stretch::write::store",
            session = %session,
            harness = %harness,
            stretch_index,
            attempts,
            "ck-mc: history stretch rewrite gave up; keeping the old text"
        );
    }
    Ok(saved)
}
