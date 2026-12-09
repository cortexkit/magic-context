use sha2::{Digest, Sha256};

use crate::context_db::StoredCompartment;
use crate::summary::render::SummaryBody;

/// The exact text counted at cut, hashed in the store, and sent to the writer.
/// The caller passes the summaries of the stretch in sequence order.
pub(crate) fn writer_input(summaries: &[StoredCompartment]) -> String {
    let mut text = String::new();
    for piece in summaries.iter().filter_map(input_piece) {
        join_piece(&mut text, &piece);
    }
    text
}

pub(super) fn input_piece(summary: &StoredCompartment) -> Option<String> {
    if crate::move_renumber::detached_summary(
        summary.start_message,
        summary.end_message,
        &summary.start_message_id,
        &summary.end_message_id,
    ) {
        return None;
    }
    let body = SummaryBody::from(summary);
    if body.is_no_content(&summary.title) {
        return None;
    }
    Some(format!(
        "## {}-{} · importance {} · {}\n{}",
        summary.start_message,
        summary.end_message,
        summary.importance,
        summary.title,
        body.at(2)
    ))
}

pub(super) fn join_piece(text: &mut String, piece: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(piece);
}

pub(crate) fn fingerprint(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}
