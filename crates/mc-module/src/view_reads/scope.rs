use std::sync::Arc;

use cortexkit_agent_identity::{AgentStatus, WhereStatus};
use cortexkit_project_identity::Presence;
use cortexkit_role_compaction::read::SessionRef;

use crate::catalog::{self, Preset};
use crate::client::RunnerClient;
use crate::memory_context::{self, ContextAnswer};
use crate::memory_levels::Authority;
use crate::memory_profile::{project, visibility::Reader, EntorhinalPacks, Loader, MemoryContext};
use crate::store::SetupScope;
use crate::tool_views::read::Read;

/// A durable or resident Setup provides a lead and the expected authority,
/// not evidence that the workspace or pack still admits the read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Lead {
    pub scope: SetupScope,
    pub preset: Preset,
    pub expected: Option<MemoryContext>,
}

#[derive(Clone)]
pub(crate) struct Verified {
    context: MemoryContext,
    agent_location: Option<Residence>,
    pub authority: Authority,
    pub reader: Reader,
}

#[derive(Clone, PartialEq, Eq)]
struct Residence {
    status: WhereStatus,
    holder: Option<String>,
    epoch: i64,
}

impl Verified {
    pub fn project(&self) -> &str {
        self.context.project_id.as_deref().unwrap_or("")
    }

    pub(crate) fn same_access(&self, other: &Self) -> bool {
        self.context.same_outcome(&other.context)
            && self.context.members_digest == other.context.members_digest
            && self.context.stamp["incarnation"] == other.context.stamp["incarnation"]
            && self.agent_location == other.agent_location
            && self.reader.sql_arg() == other.reader.sql_arg()
    }
}

impl Lead {
    pub(super) async fn verify<C: RunnerClient + Send + Sync + 'static>(
        &self,
        client: &Arc<C>,
        packs: &Arc<Loader>,
        key: &SessionRef,
        config: &crate::config::Config,
        read: Read,
    ) -> Option<Verified> {
        let name = match read {
            Read::Memories => "ctx_memory",
            Read::Notes => "ctx_note",
        };
        let project_id = self
            .scope
            .project
            .as_ref()
            .map(|project| project.id.as_str());
        let policy = config.catalog_for_tool_call(self.scope.workdir.as_deref(), project_id);
        if matches!(read, Read::Memories)
            && !config
                .resolve_for_project(self.scope.workdir.as_deref(), project_id, "", 0)
                .memory_enabled
        {
            return None;
        }
        if !catalog::served_tools(self.preset, true, &serde_json::Map::new(), &policy)
            .iter()
            .any(|tool| tool.name == name)
        {
            return None;
        }
        let expected = self.expected.as_ref()?;
        if expected.loading || expected.agent_gone || expected.profile.state != "resolved" {
            return None;
        }
        let agent = self.scope.agent_id.as_deref();
        let placed = expected.workspace_head.as_ref();
        let (fresh_agent, current) = tokio::join!(
            memory_context::read_agent(client.as_ref(), key, agent),
            async {
                if let Some(head) = placed {
                    // A saved memory context does not carry a workspace head;
                    // only the live Setup or its quiet carry can name one.
                    if project_id.is_some()
                        || agent != Some(head.agent.as_str())
                        || memory_context::read_workspace_head(client.as_ref(), key, &head.agent)
                            .await
                            .ok()?
                            .as_ref()
                            != Some(head)
                    {
                        return None;
                    }
                    let (mut current, _) = project::prepare(ContextAnswer::NotAnswering, None);
                    current.workspace_head = Some(head.clone());
                    current.profile.state = "resolved".into();
                    Some(current)
                } else {
                    let project = self.scope.project.as_ref()?;
                    if crate::memory_levels::is_agent_staging_key(&project.id) {
                        return None;
                    }
                    let ContextAnswer::Answer(reply) =
                        memory_context::read_project(client.as_ref(), key, &project.root).await
                    else {
                        return None;
                    };
                    if reply.project_id.as_deref() != Some(project.id.as_str())
                        || reply.workspace_id != expected.workspace_id
                    {
                        return None;
                    }
                    let (current, load) =
                        project::prepare(ContextAnswer::Answer(reply), project_id);
                    Some(if let Some(load) = load {
                        if current.profile.pin != expected.profile.pin {
                            return None;
                        }
                        load.finish(
                            current,
                            packs,
                            Arc::new(EntorhinalPacks::new(client.clone())),
                            tokio::time::Instant::now() + memory_context::DEADLINE,
                        )
                        .await
                    } else {
                        current
                    })
                }
            },
        );
        let agent_location = if let Some(agent) = agent {
            let ContextAnswer::Answer(fresh_agent) = fresh_agent else {
                return None;
            };
            if fresh_agent.agent.agent_id != agent
                || fresh_agent.agent.status != AgentStatus::Live
                || !fresh_agent.whereabouts.known
                || fresh_agent.whereabouts.stale
                || !matches!(fresh_agent.whereabouts.moving, Presence::Missing)
            {
                return None;
            }
            let location = fresh_agent.whereabouts;
            // Two matching observations must still show that the agent is
            // held here or unclaimed, not held on another machine.
            match (&location.status, location.holder.as_deref(), location.epoch) {
                (WhereStatus::HeldHere, Some(holder), epoch) if !holder.is_empty() && epoch > 0 => {
                }
                (WhereStatus::Unclaimed, None, 0) => {}
                _ => return None,
            }
            Some(Residence {
                status: location.status,
                holder: location.holder,
                epoch: location.epoch,
            })
        } else {
            None
        };
        let current = current?;
        if current.profile != expected.profile
            || current.category_ids != expected.category_ids
            || current.project_id != expected.project_id
            || current.workspace_head != expected.workspace_head
        {
            return None;
        }
        let reader = Reader::for_view(&current)?;
        let authority = Authority::from_context(&current)?;
        Some(Verified {
            context: current,
            agent_location,
            authority,
            reader,
        })
    }
}
