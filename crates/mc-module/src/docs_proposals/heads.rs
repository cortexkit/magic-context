//! One snapshot of Entorhinal's live heads for a docs-notice publish round.

use std::collections::BTreeMap;
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use serde::Deserialize;

use crate::client::{EntorhinalRefusal, RunnerClient};

const BUDGET: Duration = Duration::from_secs(5);
const REQUEST: &[u8] = br#"{"method":"agent.fleet_identity","params":{}}"#;

#[derive(Deserialize)]
struct Reply {
    result: Fleet,
}

#[derive(Deserialize)]
struct Fleet {
    agents: Vec<Agent>,
}

#[derive(Deserialize)]
struct Agent {
    #[serde(rename = "agentId")]
    id: String,
    role: Role,
    project: Option<Project>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Role {
    Head,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Project {
    id: String,
}

#[derive(Default)]
pub(crate) struct ProjectHeads(BTreeMap<String, Option<String>>);

impl ProjectHeads {
    fn decode(reply: &[u8]) -> Result<Self, serde_json::Error> {
        let reply: Reply = serde_json::from_slice(reply)?;
        let mut heads = BTreeMap::new();
        for agent in reply.result.agents {
            if agent.role != Role::Head {
                continue;
            }
            if let Some(project) = agent.project {
                // A second head makes the project ambiguous, even if a third follows.
                heads
                    .entry(project.id)
                    .and_modify(|head| *head = None)
                    .or_insert(Some(agent.id));
            }
        }
        Ok(Self(heads))
    }

    pub(crate) fn unique_head(&self, project: &str) -> Option<&str> {
        self.0.get(project).and_then(Option::as_deref)
    }
}

/// A fleet read concerns no session. Use the module's own unscoped identity,
/// and send no change token: with one, Entorhinal may answer "unchanged"
/// without the agents, and this read needs the agent list every time.
pub(crate) async fn lookup(client: &impl RunnerClient) -> Result<ProjectHeads, String> {
    let identity = SessionRef::new(crate::MODULE_ID, "magic-context", "docs-proposal");
    let answer = tokio::time::timeout(BUDGET, client.entorhinal_call(&identity, REQUEST.to_vec()))
        .await
        .ok()
        .flatten();
    decode_answer(answer)
}

pub(crate) fn decode_answer(
    answer: Option<Result<Vec<u8>, EntorhinalRefusal>>,
) -> Result<ProjectHeads, String> {
    match answer {
        Some(Ok(bytes)) => {
            ProjectHeads::decode(&bytes).map_err(|error| format!("invalid fleet reply: {error}"))
        }
        Some(Err(refusal)) => Err(format!("fleet read refused: {}", refusal.code)),
        None => Err("no fleet reply in time".into()),
    }
}
