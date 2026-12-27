//! Read-only fleet findings from the telemetry store and bounded process-local evidence.

mod events;
mod store;
#[cfg(test)]
mod tests;

pub(crate) use events::Events;

use std::{cmp::Reverse, collections::BTreeMap};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) const OP: &str = "diagnostics.findings";
const DEFAULT_WINDOW_MS: i64 = 21_600_000;
const MAX_WINDOW_MS: i64 = 604_800_000;
const MAX_RESPONSE_BYTES: usize = 65_536;
const SUMMARY_FAILURES: &str = "summary_failures";
const NIGHTLY_FAILURES: &str = "nightly_task_failures";
const VIEW_REFUSED: &str = "view_refused";
const INDEX_FAILURES: &str = "index_write_failures";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    window_ms: Option<i64>,
}

fn window(params: Value) -> Result<i64, subc_protocol::ErrorBody> {
    let invalid = |message: String| subc_protocol::ErrorBody::new("invalid_params", message);
    let request = match params {
        Value::Null => Request::default(),
        object @ Value::Object(_) => {
            serde_json::from_value::<Request>(object).map_err(|error| invalid(error.to_string()))?
        }
        _ => {
            return Err(invalid(
                "diagnostics.findings params must be an object".into(),
            ))
        }
    };
    let window = request.window_ms.unwrap_or(DEFAULT_WINDOW_MS);
    if !(1..=MAX_WINDOW_MS).contains(&window) {
        return Err(invalid(format!(
            "diagnostics.findings window_ms must be between 1 and {MAX_WINDOW_MS}"
        )));
    }
    Ok(window)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Severity {
    Warn,
    Error,
}

#[derive(Serialize)]
struct Finding {
    check: &'static str,
    key: String,
    severity: Severity,
    count: usize,
    first_seen_ms: i64,
    last_seen_ms: i64,
    summary: String,
    samples: Vec<Value>,
    hint: &'static str,
}

#[derive(Serialize)]
struct Coverage {
    since_ms: i64,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    chats_omitted: Option<usize>,
}

#[derive(Serialize)]
struct Reply {
    generated_at_ms: i64,
    window_ms: i64,
    findings: Vec<Finding>,
    coverage: BTreeMap<&'static str, Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    findings_omitted: Option<usize>,
}

#[derive(Serialize)]
struct Body<'a> {
    result: &'a Reply,
}

impl Reply {
    fn new(now: i64, window_ms: i64) -> Self {
        Self {
            generated_at_ms: now,
            window_ms,
            findings: Vec::new(),
            coverage: BTreeMap::new(),
            findings_omitted: None,
        }
    }

    fn unavailable(&mut self, check: &'static str, hint: &'static str) {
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

    fn into_bytes(mut self) -> Vec<u8> {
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

pub(crate) async fn handle(
    db: Option<&crate::context_db::ContextDb>,
    request: &Value,
) -> subc_client_rs::HandlerOutcome {
    use subc_client_rs::HandlerOutcome;
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let window = match window(params) {
        Ok(window) => window,
        Err(error) => {
            return HandlerOutcome::Error {
                code: error.code,
                message: error.message,
            }
        }
    };
    let now = now_ms();
    #[cfg(test)]
    let now = db.and_then(|db| db.diagnostics.test_now).unwrap_or(now);
    let sources = db.map(|db| (db.path.clone(), db.diagnostics.clone()));
    // Keep SQLite and reply assembly off the runner's async executor.
    match tokio::task::spawn_blocking(move || answer(sources.as_ref(), now, window)).await {
        Ok(bytes) => HandlerOutcome::Response(bytes),
        Err(_) => HandlerOutcome::Error {
            code: "internal_error".into(),
            message: "The diagnostic reader stopped.".into(),
        },
    }
}

pub(crate) fn flow_required() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        "caller_forbidden",
        "diagnostics.findings requires an authorized flow route.",
    )
}

fn answer(
    sources: Option<&(std::path::PathBuf, std::sync::Arc<Events>)>,
    now: i64,
    window: i64,
) -> Vec<u8> {
    let conn =
        sources.and_then(|(path, _)| crate::context_db::ContextDb::diagnostics_reader(path).ok());
    let mut reply = Reply::new(now, window);
    store::collect(conn.as_ref(), &mut reply);
    if let Some(conn) = conn.as_ref() {
        restore_notice(conn, &mut reply);
    }
    drop(conn);
    events::collect(sources.map(|(_, events)| events.as_ref()), &mut reply);
    reply.into_bytes()
}

fn restore_notice(conn: &rusqlite::Connection, reply: &mut Reply) {
    let Ok(Some(note)) = crate::restore::CarryNotice::read(conn) else {
        return;
    };
    let count = note.chats + note.memories + note.notes;
    if count == 0 || note.at_ms < reply.generated_at_ms.saturating_sub(reply.window_ms) {
        return;
    }
    let chats = if note.chats == 1 { "chat" } else { "chats" };
    let memories = if note.memories == 1 {
        "memory"
    } else {
        "memories"
    };
    let notes = if note.notes == 1 { "note" } else { "notes" };
    reply.findings.push(Finding {
        check: "restore_records_left_in_undo",
        key: key(&[&note.at_ms.to_string()]),
        severity: Severity::Warn,
        count,
        first_seen_ms: note.at_ms,
        last_seen_ms: note.at_ms,
        summary: format!(
            "The restore could not bring over {} {chats}, {} {memories}, and {} {notes} made on this computer. They are kept in the undo folder for 30 days.",
            note.chats, note.memories, note.notes
        ),
        samples: vec![],
        hint: "The backup and the rest of the readable local work were brought back.",
    });
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_millis().min(i64::MAX as u128) as i64)
}

fn at(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || ms.to_string(),
        |time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
}

fn key(parts: &[&str]) -> String {
    serde_json::to_string(parts).expect("string keys serialize")
}

fn bounded_id(id: &str) -> String {
    use sha2::{Digest, Sha256};
    if id.len() <= 256 {
        id.into()
    } else {
        format!("sha256:{:x}", Sha256::digest(id.as_bytes()))
    }
}

#[derive(Default)]
struct Series {
    count: usize,
    first: i64,
    last: i64,
    samples: Vec<Value>,
}

impl Series {
    fn add(&mut self, at_ms: i64, sample: impl FnOnce() -> Value) {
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

    fn finding(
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

    fn coverage(&mut self, since_ms: i64) {
        self.samples[0]["coverage_since_ms"] = json!(since_ms);
    }
}
