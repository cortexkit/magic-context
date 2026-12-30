//! Entorhinal's context reads. The folder supplies the project, workspace,
//! kind and project pack. The agent read supplies agent metadata only.
//! Ported from the memory-levels card (`crates/mc-module/src/memory_context/`
//! at `75adf757`).

pub mod project_registry;
mod workspace_head;
pub use workspace_head::FleetPlacement;

use std::time::Duration;

use cortexkit_agent_identity::ContextSessionParams;
use cortexkit_project_identity::{Outcome, Presence, RefusalCode, Request};
use cortexkit_role_compaction::read::SessionRef;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::client::RunnerClient;
#[cfg(any(test, feature = "test-support"))]
use crate::memory_profile::resolve;
use crate::memory_profile::MemoryContext;

pub use crate::memory_profile::{ContextAnswer, ProjectContext, SessionContext, WorkspaceHead};

/// How long one Entorhinal read may take, wait for the connection included.
pub const DEADLINE: Duration = Duration::from_millis(500);

/// Resolve a session's memory context: the project read for `folder`, the
/// agent's pins when the route names an agent, then the profile choice.
/// A read that does not answer leaves a provisional choice: the bundled
/// profile if the project didn't answer, or the project's default if the
/// agent's pins couldn't be read.
#[cfg(any(test, feature = "test-support"))]
pub async fn read<C: RunnerClient>(
    client: &C,
    session: &SessionRef,
    folder: &str,
    agent_id: Option<&str>,
) -> MemoryContext {
    let project = read_project(client, session, folder, false).await;
    let agent = read_agent(client, session, agent_id).await;
    let mut context = resolve(&project, &agent, &crate::memory_profile::installed());
    // Entorhinal refuses `context.session` for a retired or merged agent
    // with `gone`; remember it so the session is not recorded for that
    // agent again (see `MemoryContext::agent_gone`).
    context.agent_gone = matches!(
        &agent,
        ContextAnswer::Refused {
            code: RefusalCode::Gone,
            ..
        }
    );
    // A terminal `gone` refusal says there can be no pins. An unknown
    // refusal cannot establish their absence; neither can a failed read.
    context.session_read_incomplete = matches!(project, ContextAnswer::Answer(_))
        && agent_id.is_some()
        && !matches!(agent, ContextAnswer::Answer(_))
        && !context.agent_gone;
    context
}

/// The params of `context.project`. `include_unmanaged` isn't in the shared
/// type yet.
#[derive(Serialize)]
struct ProjectParams<'a> {
    folder: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    include_unmanaged: bool,
}

/// `personal` says that the read is for a person's own chat or project.
/// Entorhinal answers "no project" for a folder that no Fonso works in,
/// unless the read asks for such folders; then the person's project is named.
/// A Fonso's read never asks, so it can't reach a person's memories that way.
pub async fn read_project<C: RunnerClient>(
    client: &C,
    session: &SessionRef,
    folder: &str,
    personal: bool,
) -> ContextAnswer<ProjectContext> {
    let params = ProjectParams {
        folder,
        include_unmanaged: personal,
    };
    let decode = if personal {
        decode_personal_project
    } else {
        decode_reply
    };
    read_one(
        client,
        session,
        Request::new("context.project", params),
        decode,
    )
    .await
}

/// A reply that names a person's project marks it `unmanaged`. The caller
/// asked for such a project, so the mark says nothing new, and the strict
/// reader below would refuse a member that it doesn't know.
fn decode_personal_project(bytes: &[u8]) -> ContextAnswer<ProjectContext> {
    let Ok(mut reply) = serde_json::from_slice::<Value>(bytes) else {
        return ContextAnswer::NotAnswering;
    };
    if let Some(result) = reply.get_mut("result").and_then(Value::as_object_mut) {
        if result.get("unmanaged") == Some(&Value::Bool(true)) {
            result.remove("unmanaged");
        }
    }
    decode_reply(&serde_json::to_vec(&reply).expect("a JSON value"))
}

pub async fn read_agent<C: RunnerClient>(
    client: &C,
    session: &SessionRef,
    agent_id: Option<&str>,
) -> ContextAnswer<SessionContext> {
    let Some(agent) = agent_id else {
        return ContextAnswer::NotAnswering;
    };
    read_one(
        client,
        session,
        Request::new(
            "context.session",
            ContextSessionParams::new(agent.to_owned()),
        ),
        decode_reply,
    )
    .await
}

pub fn apply_agent(
    context: &mut MemoryContext,
    asked: bool,
    answer: ContextAnswer<SessionContext>,
) {
    if !asked {
        return;
    }
    match answer {
        ContextAnswer::Answer(reply) => {
            context.agent_gone = false;
            context.session_read_incomplete = false;
            context.catalog_generations = serde_json::to_value(reply.catalog_generations)
                .expect("catalog generations JSON")
                .as_array()
                .expect("catalog generations array")
                .clone();
            // Legacy project pins are diagnosable but never affect selection.
            // The agent-role pack is applied separately from the project pack.
            context.ignored_project_pins = reply
                .pins
                .iter()
                .filter_map(|pin| {
                    let pin = serde_json::to_value(pin).expect("pin JSON");
                    (pin["kind"] == "memory-profile"
                        && (pin["role"].is_null() || pin["role"] == "project"))
                        .then(|| pin["name"].as_str().map(str::to_owned))
                        .flatten()
                })
                .collect();
            context.ignored_project_pins.sort_unstable();
            context.ignored_project_pins.dedup();
        }
        ContextAnswer::Refused {
            code: RefusalCode::Gone,
            ..
        } => {
            context.agent_gone = true;
            context.session_read_incomplete = false;
            context.catalog_generations.clear();
            context.ignored_project_pins.clear();
        }
        // A missing answer cannot undo a known retirement.
        _ => context.session_read_incomplete = !context.agent_gone,
    }
}

async fn read_one<C: RunnerClient, T, P: Serialize>(
    client: &C,
    session: &SessionRef,
    request: Request<P>,
    decode: fn(&[u8]) -> ContextAnswer<T>,
) -> ContextAnswer<T> {
    let body = serde_json::to_vec(&request).expect("context request is JSON");
    match tokio::time::timeout(DEADLINE, client.entorhinal_call(session, body)).await {
        Ok(Some(Ok(bytes))) => decode(&bytes),
        Ok(Some(Err(refusal)))
            if !matches!(refusal.code.as_str(), "unknown_module" | "unknown_method") =>
        {
            ContextAnswer::Refused {
                code: serde_json::from_value(Value::String(refusal.code))
                    .expect("refusal codes include unknown strings"),
                message: refusal.message,
                detail: refusal.detail.unwrap_or(Value::Null),
            }
        }
        _ => ContextAnswer::NotAnswering,
    }
}

// The shared wire types accept future fields and missing nullable keys. A
// memory context needs a complete, closed snapshot, so a reply is accepted
// only when decoding and re-serializing it gives back its raw JSON.
pub trait ContextReply: DeserializeOwned + Serialize {
    fn valid_for_context(&self) -> bool {
        true
    }
}

impl ContextReply for ProjectContext {}

impl ContextReply for SessionContext {
    fn valid_for_context(&self) -> bool {
        // context.session refuses a gone or merged agent before building a
        // result; only a standalone whereabouts read adds the elapsed time.
        self.agent.gone.is_none()
            && self.agent.merged_into.is_none()
            && match &self.whereabouts.moving {
                Presence::Present(moving) => matches!(moving.waiting_ms, Presence::Missing),
                Presence::Missing => true,
                _ => false,
            }
    }
}

pub fn decode_reply<T: ContextReply>(bytes: &[u8]) -> ContextAnswer<T> {
    let (Ok(raw), Ok(outcome)) = (
        serde_json::from_slice::<Value>(bytes),
        serde_json::from_slice::<Outcome<T>>(bytes),
    ) else {
        return ContextAnswer::NotAnswering;
    };
    match outcome {
        Outcome::Success(success)
            if raw.as_object().is_some_and(|object| object.len() == 1)
                && success.result.valid_for_context()
                && serde_json::to_value(&success.result).ok().as_ref() == raw.get("result") =>
        {
            ContextAnswer::Answer(success.result)
        }
        Outcome::Refusal(refusal)
            if raw.as_object().is_some_and(|object| {
                object.contains_key("code")
                    && object.contains_key("message")
                    && object
                        .keys()
                        .all(|key| matches!(key.as_str(), "code" | "message" | "detail"))
            }) && !matches!(
                raw.get("code").and_then(Value::as_str),
                Some("unknown_module" | "unknown_method")
            ) =>
        {
            ContextAnswer::Refused {
                code: refusal.code,
                message: refusal.message,
                detail: refusal.detail.unwrap_or(Value::Null),
            }
        }
        _ => ContextAnswer::NotAnswering,
    }
}

#[cfg(test)]
mod entorhinal_sample_tests {
    use super::{decode_reply, ContextAnswer, SessionContext};

    /// Entorhinal's own `context.session` replies for an agent pinned to an
    /// automation flow, copied from the entorhinal repository's
    /// `test-vectors/catalog-packs-v1/context.json` (commit `a3238dd`).
    /// Entorhinal releases a reply shape only after every reader decodes
    /// it, so this module's strict reader must take both replies whole; the
    /// stale one carries `stale_since_ms` on its pin.
    #[test]
    fn entorhinal_flow_pin_context_replies_are_answers() {
        let samples: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../../mc-module/testdata/entorhinal-context-samples/context.json"
        ))
        .unwrap();
        let cases: Vec<&str> = samples
            .iter()
            .map(|sample| sample["case"].as_str().unwrap())
            .collect();
        assert_eq!(cases, ["fresh-flow-context", "stale-flow-context"]);
        for sample in &samples {
            let reply = sample["reply_bytes"].as_str().unwrap();
            let answer = decode_reply::<SessionContext>(reply.as_bytes());
            assert!(
                matches!(answer, ContextAnswer::Answer(_)),
                "{} was not accepted: {answer:?}",
                sample["case"]
            );
        }
        assert!(samples[1]["reply_bytes"]
            .as_str()
            .unwrap()
            .contains("stale_since_ms"));
    }
}

#[cfg(test)]
mod personal_project_tests {
    use super::*;
    use crate::own_app::test_support::Owner;

    /// Entorhinal's own recording of the read of a person's project.
    fn recorded() -> Value {
        let all: Vec<Value> = serde_json::from_str(include_str!(
            "../../../mc-module/testdata/ento-unmanaged-projects-v1/context-project-include-unmanaged.json"
        ))
        .unwrap();
        all[0].clone()
    }

    #[test]
    fn the_recorded_reply_for_a_persons_project_is_an_answer() {
        let reply = serde_json::to_vec(&recorded()["reply"]).unwrap();
        let ContextAnswer::Answer(project) = decode_personal_project(&reply) else {
            panic!("the marked reply was refused");
        };
        assert_eq!(project.project_id.as_deref(), Some("pj-0000000000000001"));
        // Any other unknown member still makes the reply unreadable.
        let mut unknown = recorded()["reply"].clone();
        unknown["result"]["another"] = true.into();
        assert!(matches!(
            decode_personal_project(&serde_json::to_vec(&unknown).unwrap()),
            ContextAnswer::NotAnswering
        ));
    }

    #[tokio::test]
    async fn only_a_persons_read_is_told_a_persons_project() {
        let owner = Owner::new(|_, _| panic!("no call to the owner"))
            .with_personal_project("pj-0000000000000001");
        let chat = SessionRef::new("owner", "opencode2", "chat");
        for (personal, project) in [(true, Some("pj-0000000000000001")), (false, None)] {
            let ContextAnswer::Answer(reply) =
                read_project(&owner, &chat, "/fixture/repo", personal).await
            else {
                panic!("no answer");
            };
            assert_eq!(reply.project_id.as_deref(), project);
        }
        let sent = serde_json::to_value(ProjectParams {
            folder: "/fixture/repo",
            include_unmanaged: true,
        });
        assert_eq!(sent.unwrap(), recorded()["params"]);
    }
}

#[cfg(test)]
mod install_set_reader_tests;

#[cfg(any(test, feature = "test-support"))]
pub mod project_pack_tests;
