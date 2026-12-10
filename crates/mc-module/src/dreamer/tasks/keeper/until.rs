//! Read and render a memory's stored end condition independently of the
//! keeper's local state and project list.

use std::borrow::Cow;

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
