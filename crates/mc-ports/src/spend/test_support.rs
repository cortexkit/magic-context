//! A spending tracker with scripted verdicts.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use cortexkit_role_budget::CatalogAnswer;
use serde_json::Value;
use tokio::sync::mpsc;

use super::{budget, Reporter};

pub use budget::TooOld;

pub fn decode_verdict(
    bytes: &[u8],
) -> Result<cortexkit_role_budget::Verdict, cortexkit_role_budget::ReplyDecodeError> {
    budget::decode(bytes)
}

pub fn queue_is_empty(reporter: &Reporter) -> bool {
    reporter.0.state.lock().unwrap().pending.is_empty()
}

pub fn context(reporter: Option<Reporter>, project_id: Option<String>) -> super::Context {
    super::Context {
        reporter,
        owner: super::Owner { project_id },
    }
}

pub const ALLOW: &str = r#"{"result":{"decision":"allow","hold_id":"example-hold","hold_expires_at_ms":1767342600000}}"#;
pub const REFUSE: &str = r#"{"result":{"decision":"refuse","limit":{"scope":"project","period":"day","limit_nanos":1000,"spent_nanos":1000,"resets_at_ms":1767398400000}}}"#;

pub const REFUSE_OVERALL: &str = r#"{"result":{"decision":"refuse","limit":{"scope":"overall","period":"month","limit_nanos":1000,"spent_nanos":1000,"resets_at_ms":1767398400000}}}"#;
pub const REFUSE_CREDENTIAL: &str = r#"{"result":{"decision":"refuse","limit":{"scope":"sign_in","id":"apikey:voyage","period":"day","limit_nanos":1000,"spent_nanos":1000,"resets_at_ms":1767398400000}}}"#;

pub enum Answer {
    Reply(&'static str),
    Absent,
    Down,
    Hang,
}

struct Tracker {
    seen: mpsc::UnboundedSender<Value>,
    answers: Mutex<VecDeque<Answer>>,
    installed: Option<CatalogAnswer>,
}

#[async_trait::async_trait]
impl budget::Route for Tracker {
    async fn call(&self, body: Vec<u8>, _: Duration) -> Result<Vec<u8>, budget::RouteFailure> {
        let body: Value = serde_json::from_slice(&body).unwrap();
        self.seen.send(body.clone()).unwrap();
        if body["method"] == "budget.release" {
            return Ok(br#"{"result":{"released":true}}"#.to_vec());
        }
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("extra verdict call");
        match answer {
            Answer::Reply(bytes) => Ok(bytes.as_bytes().to_vec()),
            Answer::Absent => Err(budget::RouteFailure::NotInstalled),
            Answer::Down => Err(budget::RouteFailure::Unavailable),
            Answer::Hang => std::future::pending().await,
        }
    }

    async fn tracker(&self) -> Option<CatalogAnswer> {
        self.installed
    }
}

/// A tracker from before it said whether limits exist.
pub fn tracker(
    reporter: &Reporter,
    answers: impl IntoIterator<Item = Answer>,
) -> mpsc::UnboundedReceiver<Value> {
    tracker_that(
        reporter,
        Some(CatalogAnswer::CompleteWithoutProvider),
        answers,
    )
}

/// `installed` is what the service says about a tracker that knows the word.
pub fn tracker_that(
    reporter: &Reporter,
    installed: Option<CatalogAnswer>,
    answers: impl IntoIterator<Item = Answer>,
) -> mpsc::UnboundedReceiver<Value> {
    let (seen, requests) = mpsc::unbounded_channel();
    reporter.bind_budget(Tracker {
        seen,
        answers: Mutex::new(answers.into_iter().collect()),
        installed,
    });
    requests
}
