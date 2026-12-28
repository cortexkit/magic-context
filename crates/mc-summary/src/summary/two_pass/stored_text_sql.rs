//! Text cleared when a summarizer request settles.

pub(crate) use crate::context_db::first_turn::clear_stage;

/// How long the texts of a failed attempt stay readable, counted from the
/// send: no column says when a row was settled.
pub(crate) const KEEP_FAILED_MS: i64 = 14 * 24 * 60 * 60 * 1000;

/// A JSON column without the named members. Anything but JSON text is left as
/// it is.
macro_rules! without {
    ($column:literal, $members:literal) => {
        concat!(
            "CASE WHEN typeof(",
            $column,
            ") = 'text' AND json_valid(",
            $column,
            ") THEN json_remove(",
            $column,
            ", ",
            $members,
            ") ELSE ",
            $column,
            " END"
        )
    };
}

pub(crate) const CHECK_REQUEST: &str = without!(
    "request_json",
    "'$.prompt', '$.system', '$.input', '$.operands', '$.pairs'"
);
/// The verdicts stay: a decision asked for again reads them instead of
/// sending the check once more.
pub(crate) const CHECK_REPLY: &str =
    without!("reply_json", "'$.text', '$.reasoning', '$.messages'");
