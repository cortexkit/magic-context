//! Validated historian output ready to store in mc.db.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A historian-extracted event. The event kind is the XML element name; fields
/// are child element text keyed by element name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedEvent {
    pub kind: String,
    #[serde(default)]
    pub at_compartment: Option<u64>,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
}

/// A compartment whose raw endpoints have been resolved to provider message ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedCompartment {
    pub sequence: u64,
    pub start_message: u64,
    pub end_message: u64,
    pub start_message_id: String,
    pub end_message_id: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub p1: Option<String>,
    #[serde(default)]
    pub p2: Option<String>,
    #[serde(default)]
    pub p3: Option<String>,
    #[serde(default)]
    pub p4: Option<String>,
    #[serde(default)]
    pub importance: Option<u64>,
    #[serde(default)]
    pub episode_type: Option<String>,
}
/// A detached summary covers no native entries: its range is `0..0` and
/// both endpoint ids are empty. Import writes this for history before an Oh
/// My Pi reset, in sequence before any summary that covers runner messages.
/// Moves carry it unchanged; it contributes text but no coverage or cut.
pub fn detached_summary(start: i64, end: i64, start_id: &str, end_id: &str) -> bool {
    start == 0 && end == 0 && start_id.is_empty() && end_id.is_empty()
}
