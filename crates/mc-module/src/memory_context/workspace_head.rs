//! Workspace placement comes from Entorhinal's fleet, not the chat's folder.

use cortexkit_role_compaction::read::SessionRef;
use serde::Deserialize;

use crate::client::RunnerClient;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspaceHead {
    pub agent: String,
    pub workspace: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FleetPlacement {
    answered: Option<(String, Option<WorkspaceHead>)>,
    warned: bool,
    warned_reserved_project: bool,
}

impl FleetPlacement {
    pub(crate) fn reject_project(&mut self, session: &SessionRef, project: &str) {
        if !std::mem::replace(&mut self.warned_reserved_project, true) {
            tracing::warn!(session = %session.session, %project, "ck-mc: session: project id uses the reserved agent memory namespace; project memory is unavailable");
        }
    }

    pub(crate) async fn at_setup(
        &mut self,
        client: &impl RunnerClient,
        session: &SessionRef,
        agent: Option<&str>,
    ) -> Option<WorkspaceHead> {
        let Some(agent) = agent else {
            self.answered = None;
            return None;
        };
        if let Some((id, head)) = &self.answered {
            if id == agent {
                return head.clone();
            }
        }
        self.answered = None;
        match read(client, session, agent).await {
            Ok(head) => {
                self.answered = Some((agent.to_owned(), head.clone()));
                head
            }
            Err(reason) => {
                if !std::mem::replace(&mut self.warned, true) {
                    tracing::warn!(session = %session.session, %agent, %reason, "ck-mc: session: Entorhinal fleet placement could not be read; workspace-head memory is unavailable until Setup retries");
                }
                None
            }
        }
    }
}

async fn read(
    client: &impl RunnerClient,
    session: &SessionRef,
    agent: &str,
) -> Result<Option<WorkspaceHead>, String> {
    let request = br#"{"method":"agent.fleet_identity","params":{}}"#.to_vec();
    match tokio::time::timeout(super::DEADLINE, client.entorhinal_call(session, request)).await {
        Ok(Some(Ok(bytes))) => decode(&bytes, agent),
        Ok(Some(Err(refusal))) => Err(format!("fleet read refused: {}", refusal.code)),
        _ => Err("no fleet reply in time".into()),
    }
}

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
    role: String,
    project: Option<serde_json::Value>,
    workspace: Option<Workspace>,
}

#[derive(Deserialize)]
struct Workspace {
    id: String,
}

fn decode(bytes: &[u8], agent: &str) -> Result<Option<WorkspaceHead>, String> {
    let reply: Reply = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    let mut matching = reply
        .result
        .agents
        .into_iter()
        .filter(|row| row.id == agent);
    let Some(row) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Err("fleet reply names the same agent more than once".into());
    }
    Ok(row
        .workspace
        .filter(|workspace| {
            row.role == "workspace_head" && row.project.is_none() && !workspace.id.trim().is_empty()
        })
        .map(|workspace| WorkspaceHead {
            agent: row.id,
            workspace: workspace.id,
        }))
}
