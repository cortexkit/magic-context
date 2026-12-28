//! Read-only fleet findings from the telemetry store and bounded process-local evidence.

mod store;
#[cfg(test)]
mod tests;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::log_findings::{
    at, bounded_id, events, key, now_ms, Coverage, Finding, Reply, Series, Severity,
    DEFAULT_WINDOW_MS, MAX_WINDOW_MS,
};
#[cfg(test)]
use crate::log_findings::{INDEX_FAILURES, MAX_RESPONSE_BYTES, VIEW_REFUSED};
pub(crate) use events::Events;

pub(crate) use mc_ports::causes::DIAGNOSTICS_FINDINGS_OP as OP;
const SUMMARY_FAILURES: &str = "summary_failures";
const NIGHTLY_FAILURES: &str = "nightly_task_failures";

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
