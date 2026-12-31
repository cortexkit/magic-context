//! This computer's Message Bus manages the hub. A reply is never a substitute
//! for seeing the mailbox over the federation login.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use subc_client_rs::{CallOptions, SubcConsumer};
use subc_protocol::{BindIdentity, RouteTarget};

const MODULE: &str = "ckbus";
const CAPABILITY: &str = "hub-memory-box/v1";

#[derive(Clone, Copy, Debug, Default)]
pub(super) enum Step {
    #[default]
    Read,
    ChangeOver,
    DeleteOld,
}

impl Step {
    fn body(self) -> Value {
        let params = match self {
            Self::Read => json!({}),
            Self::ChangeOver => json!({"step": "change_over"}),
            Self::DeleteOld => json!({"step": "delete_old"}),
        };
        json!({"method": "ckbus.hub_memory", "params": params})
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum State {
    NotHub,
    Old,
    Changing { error: Option<String> },
    Changed { changed_at_ms: i64 },
    OldDeleted,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    State(State),
    NotReady(Duration),
    Refused(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Result(State),
    Error(Refusal),
}

#[derive(Deserialize)]
struct Refusal {
    code: String,
    message: String,
    detail: Option<Value>,
}

fn decode(bytes: &[u8]) -> Answer {
    match serde_json::from_slice(bytes) {
        Ok(Reply::Result(state)) => Answer::State(state),
        Ok(Reply::Error(error)) => {
            if error.code == "not_ready" {
                if let Some(after) = error
                    .detail
                    .and_then(|detail| detail["retry_after_ms"].as_u64())
                    .filter(|after| *after > 0)
                {
                    return Answer::NotReady(Duration::from_millis(after));
                }
            }
            Answer::Refused(format!("{}: {}", error.code, error.message))
        }
        Err(_) => Answer::Refused("unexpected reply from the Message Bus".into()),
    }
}

pub(super) async fn capable(consumer: &SubcConsumer) -> Result<bool, String> {
    let catalog = consumer
        .catalog_snapshot(Some(MODULE))
        .await
        .map_err(|error| error.to_string())?;
    Ok(catalog.modules.into_iter().any(|entry| {
        entry.module_id == MODULE
            && entry
                .capabilities
                .is_some_and(|caps| caps.provides.iter().any(|cap| cap == CAPABILITY))
    }))
}

pub(super) async fn call(consumer: &SubcConsumer, step: Step) -> Answer {
    let result = consumer
        .call(
            RouteTarget::ManagementSurface {
                module_id: MODULE.into(),
            },
            BindIdentity::new(crate::MODULE_ID, "bus"),
            serde_json::to_vec(&step.body()).expect("fixed hub request"),
            CallOptions {
                timeout: Duration::from_secs(5),
                ..Default::default()
            },
        )
        .await;
    match result {
        Ok(bytes) => decode(&bytes),
        Err(error) => Answer::Refused(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_every_recorded_hub_memory_case() {
        let recording = include_str!("../../../testdata/hub-memory-box-v1/cases.jsonl");
        assert_eq!(recording.lines().count(), 21);
        for line in recording.lines() {
            let case: Value = serde_json::from_str(line).unwrap();
            let request = &case["request"];
            match request["params"]["step"].as_str() {
                Some("change_over") if request["params"].as_object().unwrap().len() == 1 => {
                    assert_eq!(*request, Step::ChangeOver.body())
                }
                Some("delete_old") => assert_eq!(*request, Step::DeleteOld.body()),
                None if request["params"]
                    .as_object()
                    .is_some_and(|params| params.is_empty()) =>
                {
                    assert_eq!(*request, Step::Read.body())
                }
                _ => {}
            }
            let actual = decode(&serde_json::to_vec(&case["response"]).unwrap());
            let expected = match case["case"].as_str().unwrap() {
                "not-ready-before-view" | "server-not-ready" => {
                    Answer::NotReady(Duration::from_secs(1))
                }
                "not-hub-read" | "not-hub-change" | "not-hub-delete" => {
                    Answer::State(State::NotHub)
                }
                "old" => Answer::State(State::Old),
                "changing" => Answer::State(State::Changing {
                    error: Some("seal HUB_MEMORY: request timed out".into()),
                }),
                "change-over" | "changed" | "repeat-change-over" => Answer::State(State::Changed {
                    changed_at_ms: 1800000000123,
                }),
                "delete-old" | "old-deleted" | "repeat-delete-old" => {
                    Answer::State(State::OldDeleted)
                }
                "wrong-module" | "direct-caller" | "no-principal" => Answer::Refused(
                    "not admitted: ckbus.hub_memory answers only reserved:magic-context".into(),
                ),
                "unknown-member" | "malformed-params" => Answer::Refused(
                    "bad request: ckbus.hub_memory expects only an optional step".into(),
                ),
                "unknown-step" => {
                    Answer::Refused("bad request: unknown ckbus.hub_memory step".into())
                }
                "delete-before-change" | "delete-while-changing" => {
                    Answer::Refused("not_changed: change over before deleting".into())
                }
                other => panic!("unrecognized case {other}"),
            };
            assert_eq!(actual, expected, "{}", case["case"]);
        }
    }
}
