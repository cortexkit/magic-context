//! Bounded findings and the process-local events they summarize.

use std::{cmp::Reverse, collections::BTreeMap};

use serde::Serialize;
use serde_json::{json, Value};

#[path = "diagnostics_findings/events.rs"]
pub(crate) mod events;

pub(crate) const DEFAULT_WINDOW_MS: i64 = 21_600_000;
pub(crate) const MAX_WINDOW_MS: i64 = 604_800_000;
pub(crate) const MAX_RESPONSE_BYTES: usize = 65_536;
pub(crate) const VIEW_REFUSED: &str = "view_refused";
pub(crate) const INDEX_FAILURES: &str = "index_write_failures";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Severity {
    Warn,
    Error,
}

#[derive(Serialize)]
pub(crate) struct Finding {
    pub(crate) check: &'static str,
    pub(crate) key: String,
    pub(crate) severity: Severity,
    pub(crate) count: usize,
    pub(crate) first_seen_ms: i64,
    pub(crate) last_seen_ms: i64,
    pub(crate) summary: String,
    pub(crate) samples: Vec<Value>,
    pub(crate) hint: &'static str,
}

#[derive(Serialize)]
pub(crate) struct Coverage {
    pub(crate) since_ms: i64,
    pub(crate) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chats_omitted: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct Reply {
    pub(crate) generated_at_ms: i64,
    pub(crate) window_ms: i64,
    pub(crate) findings: Vec<Finding>,
    pub(crate) coverage: BTreeMap<&'static str, Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) findings_omitted: Option<usize>,
}

#[derive(Serialize)]
struct Body<'a> {
    result: &'a Reply,
}

impl Reply {
    pub(crate) fn new(now: i64, window_ms: i64) -> Self {
        Self {
            generated_at_ms: now,
            window_ms,
            findings: Vec::new(),
            coverage: BTreeMap::new(),
            findings_omitted: None,
        }
    }

    pub(crate) fn unavailable(&mut self, check: &'static str, hint: &'static str) {
        self.findings.push(Finding {
            check: "evidence_unavailable",
            key: check.into(),
            severity: Severity::Error,
            count: 1,
            first_seen_ms: self.generated_at_ms,
            last_seen_ms: self.generated_at_ms,
            summary: format!(
                "Magic Context could not read evidence for {check} at {}.",
                at(self.generated_at_ms)
            ),
            samples: vec![],
            hint,
        });
    }

    pub(crate) fn into_bytes(mut self) -> Vec<u8> {
        for finding in &mut self.findings {
            if let Some((cut, _)) = finding.summary.char_indices().nth(400) {
                finding.summary.truncate(cut);
            }
            finding.samples.truncate(5);
        }
        self.findings.sort_unstable_by(|a, b| {
            (Reverse(a.severity), Reverse(a.count), a.check, &a.key).cmp(&(
                Reverse(b.severity),
                Reverse(b.count),
                b.check,
                &b.key,
            ))
        });
        // JSON arrays add only a comma per extra element. Count the compact
        // envelope and the omission field too, without serializing the tail.
        let findings = std::mem::take(&mut self.findings);
        let total = findings.len();
        let mut size = serde_json::to_vec(&Body { result: &self })
            .expect("findings serialize")
            .len();
        for finding in findings {
            let kept = self.findings.len();
            size += usize::from(kept != 0)
                + serde_json::to_vec(&finding)
                    .expect("finding serializes")
                    .len();
            let omitted = total - kept - 1;
            let overhead = if omitted == 0 {
                0
            } else {
                ",\"findings_omitted\":".len() + omitted.to_string().len()
            };
            if size + overhead >= MAX_RESPONSE_BYTES {
                self.findings_omitted = Some(total - kept);
                break;
            }
            self.findings.push(finding);
        }
        serde_json::to_vec(&Body { result: &self }).expect("findings serialize")
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_millis().min(i64::MAX as u128) as i64)
}

pub(crate) fn at(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || ms.to_string(),
        |time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
}

pub(crate) fn key(parts: &[&str]) -> String {
    serde_json::to_string(parts).expect("string keys serialize")
}

pub(crate) fn bounded_id(id: &str) -> String {
    use sha2::{Digest, Sha256};
    if id.len() <= 256 {
        id.into()
    } else {
        format!("sha256:{:x}", Sha256::digest(id.as_bytes()))
    }
}

#[derive(Default)]
pub(crate) struct Series {
    pub(crate) count: usize,
    pub(crate) first: i64,
    pub(crate) last: i64,
    pub(crate) samples: Vec<Value>,
}

impl Series {
    pub(crate) fn add(&mut self, at_ms: i64, sample: impl FnOnce() -> Value) {
        if self.count == 0 {
            self.first = at_ms;
            self.last = at_ms;
        }
        self.count += 1;
        self.first = self.first.min(at_ms);
        self.last = self.last.max(at_ms);
        if self.samples.len() < 5 {
            self.samples.push(sample());
        }
    }

    pub(crate) fn finding(
        self,
        check: &'static str,
        key: String,
        severity: Severity,
        summary: String,
        hint: &'static str,
    ) -> Finding {
        Finding {
            check,
            key,
            severity,
            count: self.count,
            first_seen_ms: self.first,
            last_seen_ms: self.last,
            summary,
            samples: self.samples,
            hint,
        }
    }

    pub(crate) fn coverage(&mut self, since_ms: i64) {
        self.samples[0]["coverage_since_ms"] = json!(since_ms);
    }
}
