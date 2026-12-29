//! The installer polls a move; no request waits for the move to finish.

use cortexkit_role_compaction::wire::Refusal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(super) const OPS: [&str; 6] = [
    "app_move.start",
    "app_move.status",
    "app_move.look_again",
    "app_move.report",
    "app_move.switched",
    "app_move.give_up",
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum App {
    Opencode2,
    Pi,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Start {
    pub move_id: String,
    pub apps: Vec<App>,
    #[serde(default)]
    pub after_switch: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Id {
    pub move_id: String,
}

const fn report_limit() -> u16 {
    100
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    pub move_id: String,
    pub after: Option<String>,
    #[serde(default = "report_limit")]
    pub limit: u16,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", content = "params", deny_unknown_fields)]
pub(super) enum Request {
    #[serde(rename = "app_move.start")]
    Start(Start),
    #[serde(rename = "app_move.status")]
    Status(Id),
    #[serde(rename = "app_move.look_again")]
    LookAgain(Id),
    #[serde(rename = "app_move.report")]
    Report(Page),
    #[serde(rename = "app_move.switched")]
    Switched(Id),
    #[serde(rename = "app_move.give_up")]
    GiveUp(Id),
}

impl Request {
    pub fn decode(body: &[u8]) -> Result<Self, Refusal> {
        let invalid = || Refusal::new("invalid_params", "The move request is not valid.", None);
        let value = crate::strict_json::from_slice(body).map_err(|_| invalid())?;
        if let Some(method) = value.get("method").and_then(Value::as_str) {
            if !OPS.contains(&method) {
                return Err(Refusal::unknown_method(method));
            }
        }
        let request: Self = serde_json::from_value(value).map_err(|_| invalid())?;
        let id = match &request {
            Self::Start(start) => {
                if start.apps.is_empty()
                    || (start.apps.len() == 2 && start.apps[0] == start.apps[1])
                    || start.apps.len() > 2
                {
                    return Err(invalid());
                }
                &start.move_id
            }
            Self::Report(page) => {
                if !(1..=500).contains(&page.limit) {
                    return Err(invalid());
                }
                &page.move_id
            }
            Self::Status(id) | Self::LookAgain(id) | Self::Switched(id) | Self::GiveUp(id) => {
                &id.move_id
            }
        };
        if id.is_empty() || id.len() > 256 || id.trim() != id || id.chars().any(char::is_control) {
            return Err(invalid());
        }
        Ok(request)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Problem {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl From<Refusal> for Problem {
    fn from(error: Refusal) -> Self {
        Self {
            code: error.code,
            message: error.message,
            detail: error.detail,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(super) struct Progress {
    pub done: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct AccountRow {
    pub kind: String,
    pub old: u64,
    pub brought: u64,
    pub left: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unexplained: i64,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Left {
    pub reason: String,
    pub kind: String,
    pub count: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct LeftItem {
    #[serde(flatten)]
    pub left: Left,
    pub app: Option<String>,
    pub name: String,
    pub folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Report {
    pub left: Vec<LeftItem>,
    pub next: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Source {
    pub schema: i64,
    pub bytes: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Status {
    pub move_id: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    pub apps: Vec<App>,
    pub old_store: Source,
    pub started_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projects: Option<Progress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chats: Option<Progress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Progress>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account: Vec<AccountRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left: Vec<Left>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<Problem>,
}
