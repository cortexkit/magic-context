use rusqlite::named_params;

use crate::context_db::ContextDb;
use crate::store::bind_unsigned;

use super::super::HistoryStretch;
use super::child::{Text, WriteOutcome};

const FIRST_RETRY_MS: i64 = 5 * 60 * 1_000;
const MAX_RETRY_MS: i64 = 6 * 60 * 60 * 1_000;

pub(super) enum Selection<'a> {
    Empty,
    Wait(i64),
    Due(&'a HistoryStretch),
}

pub(super) fn oldest_unwritten(run: &[HistoryStretch], now: i64) -> Selection<'_> {
    match run.iter().find(|stretch| !stretch.has_text()) {
        None => Selection::Empty,
        Some(stretch) => match stretch.next_attempt_at {
            Some(at) if at > now => Selection::Wait(at),
            _ => Selection::Due(stretch),
        },
    }
}

pub(crate) fn commit(
    db: &ContextDb,
    harness: &str,
    session: &str,
    sent: &HistoryStretch,
    outcome: &WriteOutcome,
    now: i64,
) -> rusqlite::Result<bool> {
    // The same borders can be re-cut after an edit. Only a matching input
    // (including an identical re-cut) can take this result, and a text wins
    // over any later failure, even if it was written by another owner.
    const MATCH_SENT: &str = " WHERE session_id = :session AND harness = :harness
          AND stretch_index = :index AND first_sequence = :first AND last_sequence = :last
          AND input_fingerprint = :input AND p4 IS NULL";
    db.with_connection(|conn| match outcome {
        WriteOutcome::Written(Text { forms, form_tokens, model }) => conn.execute(
            &format!("UPDATE history_stretches SET p1 = :p1, p2 = :p2, p3 = :p3, p4 = :p4,
                p1_tokens = :t1, p2_tokens = :t2, p3_tokens = :t3, p4_tokens = :t4,
                model = :model, written_at = :now, attempts = 0, next_attempt_at = NULL{MATCH_SENT}"),
            named_params! {
                ":session": session, ":harness": harness, ":index": sent.stretch_index,
                ":first": sent.first_sequence, ":last": sent.last_sequence, ":input": sent.input_fingerprint,
                ":p1": forms[0], ":p2": forms[1], ":p3": forms[2], ":p4": forms[3],
                ":t1": form_tokens[0].map(bind_unsigned).transpose()?,
                ":t2": form_tokens[1].map(bind_unsigned).transpose()?,
                ":t3": form_tokens[2].map(bind_unsigned).transpose()?,
                ":t4": form_tokens[3].map(bind_unsigned).transpose()?,
                ":model": model, ":now": now,
            },
        ),
        outcome => {
            let failed = matches!(outcome, WriteOutcome::FailedAttempt);
            // Use the stored attempt count, not the count at send time: an
            // identical re-cut may accept the result on a freshly cut row.
            conn.execute(
                &format!("UPDATE history_stretches SET attempts = attempts + :failed,
                    next_attempt_at = :now + CASE WHEN :failed = 0 THEN :first_retry
                    ELSE MIN(:first_retry << MIN(MAX(attempts, 0), 7), :max_retry) END{MATCH_SENT}"),
                named_params! {
                    ":session": session, ":harness": harness, ":index": sent.stretch_index,
                    ":first": sent.first_sequence, ":last": sent.last_sequence, ":input": sent.input_fingerprint,
                    ":failed": failed, ":now": now, ":first_retry": FIRST_RETRY_MS, ":max_retry": MAX_RETRY_MS,
                },
            )
        }
    }).map(|changed| changed != 0)
}
