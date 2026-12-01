//! Entorhinal's answers a retire acts on: `agent.resolve`, `agent.sessions`
//! and `agent.fleet_identity`.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cortexkit_agent_identity::{
    AgentResolveParams, AgentResolveReply, AgentSessionsParams, AgentSessionsReply, AgentStatus,
    GoneReason, Outcome,
    RefusalCode, Request, SessionRole,
};

use super::rows::Role;
use crate::client::{EntorhinalRefusal, RunnerClient};

/// How long one call waits for Entorhinal.
const BUDGET: Duration = Duration::from_secs(5);

/// The page size asked of `agent.sessions`: Entorhinal's largest.
pub(crate) const SESSIONS_PAGE: u64 = 500;

/// How many pages of one agent's sessions a pass reads at most: 100,000
/// sessions. An agent with more, or a cursor that never ends, fails its
/// attribution for the pass instead of looping.
pub(crate) const SESSIONS_PAGES: usize = 200;

/// What `agent.resolve` said about an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Resolution {
    /// Live (an archived agent resolves live too).
    Live,
    /// Retired: `gone` with reason `deleted`.
    Deleted,
    /// Merged into the named agent.
    Merged(String),
    /// Entorhinal on this computer does not know the agent (yet).
    Unknown,
    /// No usable answer: a refusal, no answer in time, an answer that does
    /// not decode, or one that does not hang together. Nothing is done on it.
    Failed(String),
}

/// One row of `agent.sessions`. `runner` is `None` on old rows that never
/// recorded one; `harness` and `session` are `None` on a binding with no
/// local session, which names nothing to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListedSession {
    pub runner: Option<String>,
    pub harness: Option<String>,
    pub session: Option<String>,
    pub role: Role,
}

/// One page of `agent.sessions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionsPage {
    pub sessions: Vec<ListedSession>,
    pub next_cursor: Option<String>,
}

/// The reads a retire makes of Entorhinal.
pub(crate) trait Registry: Send + Sync + 'static {
    fn resolve(&self, agent: &str) -> impl Future<Output = Resolution> + Send;
    fn sessions(
        &self,
        agent: &str,
        cursor: Option<&str>,
    ) -> impl Future<Output = Result<SessionsPage, String>> + Send;
    /// Every agent Entorhinal's fleet-wide identity list names `gone`
    /// (`agent.list {include_gone: true}`), read in full; `Err` when the list
    /// could not be read to its end.
    fn gone_list(&self) -> impl Future<Output = Result<Vec<(String, ListedGone)>, String>> + Send;
}

/// Why `agent.list` names an agent gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ListedGone {
    /// Retired: its chats are deleted once two `agent.resolve` answers say
    /// so.
    Deleted,
    /// Merged into the named agent, whose chats its chats now are.
    Merged(String),
}

/// [`Registry`] over the module's route to Entorhinal's management surface.
pub(crate) struct Entorhinal<C> {
    pub client: Arc<C>,
}

type Answer = Option<Result<Vec<u8>, EntorhinalRefusal>>;

impl<C: RunnerClient + Send + Sync + 'static> Entorhinal<C> {
    async fn call(&self, body: Vec<u8>) -> Answer {
        // The reads concern no session of their own, so they are made under
        // the module's own move participant, as the agent-data lookups are.
        let identity = crate::agent_data::resolve::lookup_identity();
        tokio::time::timeout(BUDGET, self.client.entorhinal_call(&identity, body))
            .await
            .ok()
            .flatten()
    }
}

impl<C: RunnerClient + Send + Sync + 'static> Registry for Entorhinal<C> {
    async fn resolve(&self, agent: &str) -> Resolution {
        let request = Request::new("agent.resolve", AgentResolveParams::new(agent.to_owned()));
        let body = serde_json::to_vec(&request).expect("a resolve request is JSON");
        classify(agent, self.call(body).await)
    }

    async fn sessions(&self, agent: &str, cursor: Option<&str>) -> Result<SessionsPage, String> {
        let request = Request::new(
            "agent.sessions",
            AgentSessionsParams::new(
                agent.to_owned(),
                cursor.map(str::to_owned),
                Some(SESSIONS_PAGE),
                None,
            ),
        );
        let body = serde_json::to_vec(&request).expect("a sessions request is JSON");
        match self.call(body).await {
            Some(Ok(bytes)) => decode_sessions(&bytes),
            Some(Err(refusal)) => Err(format!("refused: {} ({})", refusal.code, refusal.message)),
            None => Err("no answer".into()),
        }
    }

    async fn gone_list(&self) -> Result<Vec<(String, ListedGone)>, String> {
        // `agent.list` has no typed request and reply in
        // cortexkit-agent-identity 0.1.6, and its wire shape is not written
        // by hand here: until the typed read ships, the list is unavailable
        // and the check asks about stamped agents alone.
        Err("agent.list is not available in this build".into())
    }
}

/// What `agent.resolve`'s answer for `requested` means. A retired agent is
/// recognized only by the whole of Entorhinal's record for one: status
/// `retired` with `gone` reason `deleted`; anything that does not hang
/// together is [`Resolution::Failed`], so it never leads to a deletion.
pub(crate) fn classify(requested: &str, answer: Answer) -> Resolution {
    if !super::usable_agent(requested) {
        return Resolution::Failed("an empty agent id is never asked about".into());
    }
    let bytes = match answer {
        Some(Ok(bytes)) => bytes,
        Some(Err(refusal)) if refusal.code == "unknown_agent" => return Resolution::Unknown,
        Some(Err(refusal)) => {
            return Resolution::Failed(format!("refused: {} ({})", refusal.code, refusal.message))
        }
        None => return Resolution::Failed("no answer".into()),
    };
    let reply = match serde_json::from_slice::<Outcome<AgentResolveReply>>(&bytes) {
        Ok(Outcome::Success(success)) => success.result,
        Ok(Outcome::Refusal(refusal)) if refusal.code == RefusalCode::UnknownAgent => {
            return Resolution::Unknown
        }
        Ok(Outcome::Refusal(refusal)) => {
            return Resolution::Failed(format!("refused: {}", refusal.message))
        }
        Ok(_) | Err(_) => return Resolution::Failed("the answer does not decode".into()),
    };
    let agent = reply.agent;
    if agent.agent_id != requested {
        return Resolution::Failed("the answer names another agent".into());
    }
    match (&agent.status, &agent.gone, &agent.merged_into) {
        (AgentStatus::Live, None, None) => Resolution::Live,
        (AgentStatus::Unknown, None, None) => Resolution::Unknown,
        (AgentStatus::Retired, Some(gone), None) if gone.reason == GoneReason::Deleted => {
            Resolution::Deleted
        }
        (AgentStatus::Merged, Some(gone), Some(into))
            if gone.reason == GoneReason::Merged
                && super::usable_agent(into)
                && into != requested =>
        {
            Resolution::Merged(into.clone())
        }
        (_, Some(gone), _) if !matches!(gone.reason, GoneReason::Deleted | GoneReason::Merged) => {
            Resolution::Failed("gone for a reason this module does not know".into())
        }
        _ => Resolution::Failed("the answer does not hang together".into()),
    }
}

/// Decode one page of `agent.sessions`. An answer that does not decode as
/// the typed reply fails the page. Empty names count as missing.
pub(crate) fn decode_sessions(bytes: &[u8]) -> Result<SessionsPage, String> {
    let reply = match serde_json::from_slice::<Outcome<AgentSessionsReply>>(bytes) {
        Ok(Outcome::Success(success)) => success.result,
        Ok(Outcome::Refusal(refusal)) => return Err(format!("refused: {}", refusal.message)),
        Ok(_) | Err(_) => return Err("the answer does not decode".into()),
    };
    let named = |value: Option<String>| value.filter(|value| !value.is_empty());
    Ok(SessionsPage {
        sessions: reply
            .sessions
            .into_iter()
            .map(|record| ListedSession {
                runner: named(record.runner),
                harness: named(record.harness),
                session: named(record.session),
                role: match record.role {
                    Some(SessionRole::Delegated) => Role::Delegated,
                    _ => Role::Head,
                },
            })
            .collect(),
        next_cursor: reply.next_cursor,
    })
}

/// Every chat Entorhinal lists for `agent`, following its pages to the end,
/// at most [`SESSIONS_PAGES`] of them. A cursor that comes back again, or
/// more pages than that, fails the whole read: a retire acts on a complete
/// list or not at all.
pub(crate) async fn all_sessions<R: Registry>(
    registry: &R,
    agent: &str,
) -> Result<Vec<ListedSession>, String> {
    let mut found = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..SESSIONS_PAGES {
        let page = registry.sessions(agent, cursor.as_deref()).await?;
        found.extend(page.sessions);
        match page.next_cursor {
            None => return Ok(found),
            Some(next) => {
                if !seen.insert(next.clone()) {
                    return Err("Entorhinal returned a cursor it returned before".into());
                }
                cursor = Some(next);
            }
        }
    }
    Err(format!("the agent has more than {SESSIONS_PAGES} pages of chats"))
}
