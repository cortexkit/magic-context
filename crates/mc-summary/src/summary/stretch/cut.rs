use crate::context_db::ContextDb;
use crate::memory_profile::history_settings;

use super::input::{fingerprint, input_piece, join_piece};
use super::store::{Anchor, Cut};

/// Append only newly closed stretches. The built-in count is independent of
/// the session's model, so a model change cannot move a border.
pub(crate) fn cut_history_stretches(
    db: &ContextDb,
    harness: &str,
    session: &str,
    now_ms: i64,
) -> Result<(), String> {
    cut_with(
        db,
        harness,
        session,
        history_settings().target_tokens,
        now_ms,
        |text| mc_tokenizer::estimate_tokens(text) as u64,
    )
}

pub(super) fn cut_with(
    db: &ContextDb,
    harness: &str,
    session: &str,
    target: u64,
    now_ms: i64,
    mut count: impl FnMut(&str) -> u64,
) -> Result<(), String> {
    let (mut previous, tail) = super::store::history_cut_tail(db, harness, session)?;
    let mut text = String::new();
    let mut candidate = None::<Cut>;
    for row in &tail {
        let Some(piece) = input_piece(row) else {
            continue;
        };
        if let Some(mut cut) = candidate.take() {
            let end = text.len();
            join_piece(&mut text, &piece);
            let joined_tokens = count(&text);
            if cut.input_tokens > target || joined_tokens > target {
                text.truncate(end);
                cut.anchor.input_fingerprint = fingerprint(&text);
                if !super::store::insert_history_cut(
                    db,
                    harness,
                    session,
                    previous.as_ref(),
                    &cut,
                    (row.sequence, &fingerprint(&piece)),
                )? {
                    // The counted history no longer closes this stretch.
                    // A fresh check will read the new tail from disk.
                    break;
                }
                previous = Some(cut.anchor);
                text.clear();
            } else {
                cut.anchor.last_sequence = row.sequence;
                cut.last_message = row.end_message;
                cut.members += 1;
                cut.input_tokens = joined_tokens;
                candidate = Some(cut);
                continue;
            }
        }
        text.push_str(&piece);
        candidate = Some(Cut {
            anchor: Anchor {
                stretch_index: previous.as_ref().map_or(1, |p| p.stretch_index + 1),
                last_sequence: row.sequence,
                input_fingerprint: String::new(),
            },
            first_sequence: row.sequence,
            first_message: row.start_message,
            last_message: row.end_message,
            members: 1,
            input_tokens: count(&text),
            created_at: now_ms,
        });
    }
    // The last candidate still has no closing summary.
    Ok(())
}
