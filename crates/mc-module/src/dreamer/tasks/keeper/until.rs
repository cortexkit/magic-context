//! Read and render a memory's stored end condition independently of the
//! keeper's local state and project list.

use std::borrow::Cow;

/// The metadata key that keeps the end a memory had before the keeper gave it
/// a dated one, so that a later condition without a date can put it back.
pub(crate) const PRIOR_EXPIRY: &str = "until_prior_expires_at";

/// A memory row's end condition, if it is stored as text. Ignore older or
/// malformed metadata without dropping the memory from its rendered block.
macro_rules! condition_sql {
    () => {
        "CASE WHEN json_valid(metadata_json) THEN
    CASE WHEN json_type(metadata_json, '$.until.condition') = 'text'
    THEN json_extract(metadata_json, '$.until.condition') END END"
    };
}
pub(crate) use condition_sql;

/// [`condition_sql`] for a row that is already read.
pub(crate) fn condition(metadata_json: Option<&str>) -> Option<String> {
    let metadata: serde_json::Value = serde_json::from_str(metadata_json?).ok()?;
    Some(metadata["until"]["condition"].as_str()?.to_owned())
}

pub(crate) fn append<'a>(text: impl Into<Cow<'a, str>>, condition: Option<&str>) -> Cow<'a, str> {
    let text = text.into();
    let Some(condition) = condition.filter(|condition| !condition.trim().is_empty()) else {
        return text;
    };
    let mut text = text.into_owned();
    text.push_str("\nuntil: ");
    text.push_str(condition);
    Cow::Owned(text)
}
