//! Entorhinal's answers a retire acts on: `agent.resolve`, `agent.sessions`
//! and `agent.fleet_identity`.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cortexkit_agent_identity::{
    AgentFleetIdentityParams, AgentFleetIdentityReply, AgentResolveParams, AgentResolveReply,
    AgentStatus, GoneReason, Outcome, Presence, RefusalCode, Request,
};
use serde::Serialize;
use serde_json::Value;

use super::rows::Role;
use crate::client::{EntorhinalRefusal, RunnerClient};

/// How long one call waits for Entorhinal.
const BUDGET: Duration = Duration::from_secs(5);

/// The page size asked of `agent.sessions`: Entorhinal's largest.
pub(crate) const SESSIONS_PAGE: u32 = 500;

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
/// recorded one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListedSession {
    pub runner: Option<String>,
    pub harness: String,
    pub session: String,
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
    /// The ids of the live agents.
    fn fleet(&self) -> impl Future<Output = Result<Vec<String>, String>> + Send;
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
        let request = Request::new(
            "agent.resolve",
            AgentResolveParams::new(agent.to_owned()),
        );
        let body = serde_json::to_vec(&request).expect("a resolve request is JSON");
        classify(agent, self.call(body).await)
    }

    async fn sessions(&self, agent: &str, cursor: Option<&str>) -> Result<SessionsPage, String> {
        let request = Request::new(
            "agent.sessions",
            SessionsParams {
                agent_id: agent,
                cursor,
                limit: SESSIONS_PAGE,
            },
        );
        let body = serde_json::to_vec(&request).expect("a sessions request is JSON");
        match self.call(body).await {
            Some(Ok(bytes)) => decode_sessions(&bytes),
            Some(Err(refusal)) => Err(format!("refused: {} ({})", refusal.code, refusal.message)),
            None => Err("no answer".into()),
        }
    }

    async fn fleet(&self) -> Result<Vec<String>, String> {
        let request = Request::new(
            "agent.fleet_identity",
            AgentFleetIdentityParams::new(Presence::Missing),
        );
        let body = serde_json::to_vec(&request).expect("a fleet request is JSON");
        match self.call(body).await {
            Some(Ok(bytes)) => decode_fleet(&bytes),
            Some(Err(refusal)) => Err(format!("refused: {} ({})", refusal.code, refusal.message)),
            None => Err("no answer".into()),
        }
    }
}

/// What `agent.resolve`'s answer for `requested` means. A retired agent is
/// recognized only by the whole of Entorhinal's record for one: status
/// `retired` with `gone` reason `deleted`; anything that does not hang
/// together is [`Resolution::Failed`], so it never leads to a deletion.
pub(crate) fn classify(requested: &str, answer: Answer) -> Resolution {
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
            if gone.reason == GoneReason::Merged && !into.is_empty() && into != requested =>
        {
            Resolution::Merged(into.clone())
        }
        (_, Some(gone), _) if !matches!(gone.reason, GoneReason::Deleted | GoneReason::Merged) => {
            Resolution::Failed("gone for a reason this module does not know".into())
        }
        _ => Resolution::Failed("the answer does not hang together".into()),
    }
}

/// `agent.sessions`' params. The identity crate (0.1.5) has no typed request
/// with a cursor and no typed reply for this operation, so this mirrors
/// Entorhinal's own: `{agent_id, cursor?, limit?, open?}` in, `{sessions,
/// next_cursor}` out. Replace it with the crate's types once it has them.
#[derive(Serialize)]
struct SessionsParams<'a> {
    agent_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<&'a str>,
    limit: u32,
}

/// Decode one page of `agent.sessions`, reading only what a retire uses.
/// A row without `harness` or `session`, or an answer that is not the
/// expected shape, fails the page: it is a broken answer. A row whose
/// `runner` is null or absent is an old row and is kept with no runner.
pub(crate) fn decode_sessions(bytes: &[u8]) -> Result<SessionsPage, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| "the answer is not JSON".to_owned())?;
    let Some(object) = value.as_object() else {
        return Err("the answer is not an object".into());
    };
    if let Some(code) = object.get("code").and_then(Value::as_str) {
        return Err(format!("refused: {code}"));
    }
    let result = object
        .get("result")
        .and_then(Value::as_object)
        .ok_or("the answer has no result")?;
    let rows = result
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or("the answer has no sessions list")?;
    let mut sessions = Vec::with_capacity(rows.len());
    for row in rows {
        let text = |name: &str| row.get(name).and_then(Value::as_str).map(str::to_owned);
        let (Some(harness), Some(session)) = (text("harness"), text("session")) else {
            return Err("a session row has no harness or session".into());
        };
        if harness.is_empty() || session.is_empty() {
            return Err("a session row has an empty harness or session".into());
        }
        let runner = match row.get("runner") {
            None | Some(Value::Null) => None,
            Some(Value::String(runner)) if !runner.is_empty() => Some(runner.clone()),
            Some(_) => return Err("a session row has a runner that is not a name".into()),
        };
        let role = match row.get("role").and_then(Value::as_str) {
            Some("delegated") => Role::Delegated,
            _ => Role::Head,
        };
        sessions.push(ListedSession {
            runner,
            harness,
            session,
            role,
        });
    }
    let next_cursor = match result.get("next_cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) => Some(cursor.clone()),
        Some(_) => return Err("the answer's next_cursor is not a string".into()),
    };
    Ok(SessionsPage {
        sessions,
        next_cursor,
    })
}

/// The ids of the agents `agent.fleet_identity` lists.
pub(crate) fn decode_fleet(bytes: &[u8]) -> Result<Vec<String>, String> {
    match serde_json::from_slice::<Outcome<AgentFleetIdentityReply>>(bytes) {
        Ok(Outcome::Success(success)) => match success.result.agents {
            Presence::Present(agents) => Ok(agents.into_iter().map(|agent| agent.agent_id).collect()),
            _ => Err("the answer lists no agents".into()),
        },
        Ok(Outcome::Refusal(refusal)) => Err(format!("refused: {}", refusal.message)),
        Ok(_) | Err(_) => Err("the answer does not decode".into()),
    }
}
