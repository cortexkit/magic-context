use std::fmt::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::spec;

pub(crate) const MAX_CARRIED: usize = 60;

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fact {
    pub subject: String,
    pub change: String,
    pub when: String,
    #[serde(rename = "ref")]
    pub reference: String,
}

const SUBJECT: &str = "subject must be one line of at most 120 characters";
const CHANGE: &str = "change must be one line of at most 300 characters";
const WHEN: &str = "when must be a date written as YYYY-MM-DD";
const REF: &str = "ref must not be blank";

impl Fact {
    pub(crate) fn parse(item: &Value) -> Result<Self, String> {
        for (field, error) in [
            ("subject", SUBJECT),
            ("change", CHANGE),
            ("when", WHEN),
            ("ref", REF),
        ] {
            item[field].as_str().ok_or(error)?;
        }
        serde_json::from_value(item.clone()).map_err(|e| e.to_string())
    }

    pub(crate) fn check(&self, newest: Option<NaiveDate>) -> Result<(), String> {
        one_line(&self.subject, 120).then_some(()).ok_or(SUBJECT)?;
        one_line(&self.change, 300).then_some(()).ok_or(CHANGE)?;
        let when = date(&self.when).ok_or(WHEN)?;
        if newest.is_some_and(|newest| when > newest) {
            return Err("when is after the newest message in the history".into());
        }
        if self.reference.trim().is_empty() {
            return Err(REF.into());
        }
        Ok(())
    }
}

impl fmt::Display for Fact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A ref is model-written text; it must not start a new prompt line.
        let reference = escape_line_breaks(&self.reference);
        write!(
            f,
            "{}: {}: {} ({})",
            self.when, self.subject, self.change, reference
        )
    }
}

pub(super) fn escape_line_breaks(text: &str) -> String {
    text.replace('\r', "\\r").replace('\n', "\\n")
}

fn one_line(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && !text.contains(['\n', '\r']) && text.chars().count() <= max
}

pub(crate) fn date(value: &str) -> Option<NaiveDate> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || !bytes.iter().enumerate().all(|(i, &byte)| {
            if matches!(i, 4 | 7) {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
    {
        return None;
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

pub(super) fn newest_message(conn: &rusqlite::Connection) -> Result<Option<NaiveDate>, String> {
    let newest: Option<i64> = conn
        .query_row(
            "SELECT MAX(message_time_ms) FROM message_fts_rowid_map WHERE message_time_ms > 0",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("reading the newest message date: {error}"))?;
    Ok(newest
        .and_then(DateTime::from_timestamp_millis)
        .map(|at| at.date_naive()))
}

pub(crate) fn replace(list: &mut Vec<Fact>, fact: Fact) {
    let subject = fact.subject.trim().to_lowercase();
    if let Some(existing) = list
        .iter_mut()
        .find(|other| other.subject.trim().to_lowercase() == subject)
    {
        *existing = fact;
    } else {
        list.push(fact);
    }
}

pub(super) fn load(paths: &[PathBuf], root: &Path, live: &Path) -> Result<Vec<Fact>, String> {
    let mut facts = Vec::new();
    for path in paths {
        let entries: Vec<Fact> = spec::read_prior(path, root, live, "facts_from")?;
        for fact in entries {
            fact.check(None)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            facts.push(fact);
        }
    }
    // Stable sorting preserves the source file and entry order on the same day.
    facts.sort_by(|left, right| right.when.cmp(&left.when));
    Ok(facts)
}

pub(crate) fn append_context(context: &mut String, facts: &[Fact]) {
    if facts.is_empty() {
        return;
    }
    if !context.is_empty() {
        context.push_str("\n\n");
    }
    context.push_str("# Facts earlier sessions found\n\nEarlier sessions of this run found these while judging other memories. Each was read in the project's history or code. Treat them as you treat your own findings: a memory that depends on one of these things is out of date, whatever its own text says.\n");
    for fact in facts.iter().take(MAX_CARRIED) {
        write!(context, "\n- {fact}").expect("a string is writable");
    }
}

pub(super) fn schema() -> Value {
    json!({"type":"array","minItems":1,
        "description":"Facts you found while checking, which matter beyond one memory: something the project used was stopped, replaced or renamed, or the person decided something. One entry per fact. Leave it out when you found none.",
        "items":{"type":"object","additionalProperties":false,"required":["subject","change","when","ref"],"properties":{
            "subject":{"type":"string","minLength":1,"maxLength":120,"description":"What the fact is about, in a few words: the thing that changed."},
            "change":{"type":"string","minLength":1,"maxLength":300,"description":"What happened to it: stopped, replaced by something (name it), renamed (give the new name), or decided (say what)."},
            "when":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$","description":"The date it happened, as YYYY-MM-DD."},
            "ref":{"type":"string","minLength":1,"description":"Where it is shown: a history ref you opened with history_read (written as for evidence), a commit, or a file path with a line."}
        }}
    })
}
