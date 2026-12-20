use serde::Serialize;

use super::{
    read::{MemoryFacts, NoteFacts},
    record::ReduceSkipReason,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Cut {
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    omitted_items: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omitted_bytes: Option<u64>,
}

impl Cut {
    pub(crate) fn new(omitted_items: Option<u64>, omitted_bytes: Option<u64>) -> Self {
        Self {
            truncated: true,
            omitted_items,
            omitted_bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReduceSkip {
    pub(crate) range: String,
    pub(crate) reason: ReduceSkipReason,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct ReduceDetail {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) ranges: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) skipped: Vec<ReduceSkip>,
    #[serde(flatten)]
    pub(crate) cut: Option<Cut>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeepDetail {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) ranges: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) not_found: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) over_limit: Vec<String>,
    #[serde(flatten)]
    pub(crate) cut: Option<Cut>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ItemDetail<T> {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) items: Vec<T>,
    #[serde(flatten)]
    pub(crate) cut: Option<Cut>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MemoryItem {
    pub(crate) id: String,
    pub(crate) facts: MemoryFacts,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct NoteItem {
    pub(crate) id: String,
    pub(crate) facts: NoteFacts,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) age: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageRange {
    pub(crate) first_message: i64,
    pub(crate) last_message: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "source", content = "locator", rename_all = "snake_case")]
pub(crate) enum SearchLocator {
    Memory {
        id: String,
    },
    Note {
        id: String,
    },
    Primer {
        id: String,
    },
    Message(MessageRange),
    Chunk {
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        range: Option<MessageRange>,
    },
    Commit {
        hash: String,
        subject: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct HitMetadata {
    #[serde(flatten)]
    pub(crate) locator: SearchLocator,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) date: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MatchHow {
    Words,
    Meaning,
    Both,
}

/// A half-open byte range into the emitted UTF-8 excerpt, not the source text.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MatchSpan {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MatchLine {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) n: Option<i64>,
    pub(crate) text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) spans: Vec<MatchSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) how: Option<MatchHow>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MatchGroup {
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subtitle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) open: Option<String>,
    pub(crate) lines: Vec<MatchLine>,
}

#[derive(Debug, Clone)]
pub(crate) struct SearchHit {
    pub(crate) hit: HitMetadata,
    pub(crate) group: MatchGroup,
}

/// Each emitted hit has exactly one group at the same index. Cut whole
/// `SearchHit`s before projecting these arrays. Only group lines own excerpts.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SearchDetail {
    hits: Vec<HitMetadata>,
    groups: Vec<MatchGroup>,
    #[serde(flatten)]
    cut: Option<Cut>,
}

impl SearchDetail {
    pub(crate) fn new(hits: Vec<SearchHit>, cut: Option<Cut>) -> Option<Self> {
        if !(1..=200).contains(&hits.len()) || hits.iter().any(|hit| hit.group.lines.is_empty()) {
            return None;
        }
        let (hits, groups) = hits.into_iter().map(|hit| (hit.hit, hit.group)).unzip();
        Some(Self { hits, groups, cut })
    }
}
