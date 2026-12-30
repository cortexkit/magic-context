use rusqlite::{named_params, Connection, OptionalExtension, TransactionBehavior};

use crate::context_db::ContextDb;
use mc_base::storage_values::bind_unsigned;

use super::super::HistoryStretch;
use super::child::{Text, WriteOutcome};
use super::local;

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
pub(in crate::summary::stretch) const PAYER_ABANDONED: i64 = i64::MAX;
const PAYER_SETUP: i64 = i64::MAX - 1;

type SetupHolds = std::collections::HashSet<(std::path::PathBuf, String, String)>;

fn setup_holds() -> &'static std::sync::Mutex<SetupHolds> {
    static HOLDS: std::sync::OnceLock<std::sync::Mutex<SetupHolds>> = std::sync::OnceLock::new();
    HOLDS.get_or_init(Default::default)
}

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
            Some(PAYER_ABANDONED | PAYER_SETUP) => Selection::Empty,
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
            if matches!(at, PAYER_ABANDONED | PAYER_SETUP) {
                continue;
            }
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

fn write_text(conn: &Connection, rowid: i64, text: &Text, now: i64) -> rusqlite::Result<usize> {
    let Text {
        forms,
        form_tokens,
        model,
        ..
    } = text;
    conn.execute(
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
    )
}

fn write_local(
    conn: &Connection,
    rowid: i64,
    harness: &str,
    session: &str,
    sent: &HistoryStretch,
    now: i64,
) -> rusqlite::Result<usize> {
    let rows = super::super::summaries(
        conn,
        harness,
        session,
        sent.first_sequence,
        sent.last_sequence,
    )?;
    if rows.is_empty() || !sent.matches_input(&rows) {
        return Ok(0);
    }
    write_text(conn, rowid, &local::text(&rows), now)
}

/// Fill previously abandoned first writes. Already printable stretches
/// keep their stored text, including rewrites whose answer was lost.
pub(in crate::summary::stretch) fn backfill_abandoned(
    conn: &Connection,
    now: i64,
) -> rusqlite::Result<()> {
    let rows = conn
        .prepare(
            "SELECT rowid, harness, session_id, first_sequence, last_sequence, input_fingerprint
           FROM history_stretches WHERE next_attempt_at = ?1
            AND (p4 IS NULL OR (p1 IS NULL AND p2 IS NULL AND p3 IS NULL))",
        )?
        .query_map([PAYER_ABANDONED], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                HistoryStretch {
                    first_sequence: row.get(3)?,
                    last_sequence: row.get(4)?,
                    input_fingerprint: row.get(5)?,
                    ..HistoryStretch::default()
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (rowid, harness, session, sent) in rows {
        write_local(conn, rowid, &harness, &session, &sent, now)?;
    }
    Ok(())
}

/// Store a write's result on the row it was written for, retrying a write
/// that never reached a model after the first wait. False when that row is
/// gone, now covers different summaries (its input fingerprint changed), or
/// no longer owes a text.
#[cfg(any(unix, test, feature = "test-support"))]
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
        if let WriteOutcome::Written(Text { child: Some(child), .. }) = outcome {
            if !crate::attribution::child_may_publish(&tx, child, false)? {
                mc_db::side_chats::requeue(&tx, child, now)?;
                tx.commit()?;
                return Ok((Saved::Refused, None));
            }
        }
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
        if stored.next_attempt_at == Some(PAYER_ABANDONED) {
            return Ok((Saved::Refused, None));
        }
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
            WriteOutcome::Written(text) => {
                let changed = write_text(&tx, rowid, text, now)?;
                if changed != 0 {
                    mc_db::spend_restrictions::Key::stretch(harness, session, sent.stretch_index)
                        .remove_from(&tx)?;
                }
                changed
            }
            _ if exhausted.is_some() => tx.execute(
                "UPDATE history_stretches SET attempts = 0, next_attempt_at = NULL WHERE rowid = ?1",
                [rowid],
            )?,
            WriteOutcome::PlacementHold { until_ms } | WriteOutcome::SpendHold { until_ms } => tx.execute(
                "UPDATE history_stretches SET next_attempt_at = :until WHERE rowid = :rowid",
                named_params! {
                    ":rowid": rowid, ":until": until_ms,
                },
            )?,
            WriteOutcome::PayerAbandoned => {
                let written = if saved == Saved::FirstWrite {
                    write_local(&tx, rowid, harness, session, sent, now)?
                } else {
                    0
                };
                if written != 0 {
                    written
                } else {
                    // Keep the no-resend mark if the inputs have changed, or
                    // if a rewrite was replacing an already printable text.
                    tx.execute(
                        "UPDATE history_stretches SET next_attempt_at = ?2 WHERE rowid = ?1",
                        (rowid, PAYER_ABANDONED),
                    )?
                }
            }
            WriteOutcome::PayerSetup => tx.execute(
                "UPDATE history_stretches SET next_attempt_at = ?2 WHERE rowid = ?1",
                (rowid, PAYER_SETUP),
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
    if saved != Saved::Refused && matches!(outcome, WriteOutcome::PayerSetup) {
        setup_holds().lock().expect("stretch payer holds").insert((
            db.path.clone(),
            harness.to_owned(),
            session.to_owned(),
        ));
    }
    Ok(saved)
}

pub(in crate::summary) fn read_setup_holds(db: &ContextDb) -> rusqlite::Result<()> {
    let rows = db.with_connection(|conn| {
        let mut query = conn.prepare(
            "SELECT DISTINCT harness, session_id FROM history_stretches WHERE next_attempt_at = ?1",
        )?;
        let rows = query.query_map([PAYER_SETUP], |row| {
            Ok((db.path.clone(), row.get(0)?, row.get(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })?;
    let mut holds = setup_holds().lock().expect("stretch payer holds");
    holds.retain(|(path, _, _)| *path != db.path);
    holds.extend(rows);
    Ok(())
}

/// A new Setup may authorize a previously unsent stretch write.
pub async fn release_payer_setup(
    db: &std::sync::Arc<ContextDb>,
    harness: &str,
    session: &str,
    now: i64,
) {
    let key = (db.path.clone(), harness.to_owned(), session.to_owned());
    if !setup_holds()
        .lock()
        .expect("stretch payer holds")
        .remove(&key)
    {
        return;
    }
    let db = db.clone();
    let releasing = key.clone();
    let done = tokio::task::spawn_blocking(move || {
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE history_stretches SET next_attempt_at = ?1
         WHERE harness = ?2 AND session_id = ?3 AND next_attempt_at = ?4",
                rusqlite::params![now, releasing.1, releasing.2, PAYER_SETUP],
            )
        })
    })
    .await;
    if !matches!(done, Ok(Ok(_))) {
        setup_holds()
            .lock()
            .expect("stretch payer holds")
            .insert(key);
    }
}
