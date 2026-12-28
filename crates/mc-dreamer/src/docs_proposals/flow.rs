//! The two read-only operations a Basal flow may call on Magic Context's
//! management surface, and the gate that keeps flows to them.
//!
//! - `events_get {event_key, event_name, version}` serves a sealed
//!   `memory_keeper_list` or the original `docs_proposal` body and its digest,
//!   whatever the proposal's status is now.
//! - `docs_proposals.state {proposal_id}` says whether the proposal is still
//!   pending, checked against the documents as every read is
//!   ([`super::refresh`]). A flow asks it first and does nothing unless the
//!   proposal is pending.
//!
//! A route the daemon bound under a flow's scope (`flow_id` in the stamp) may
//! call these two and nothing else, on any surface the module serves:
//! [`flow_route_refusal`] refuses every other request as
//! `flow_route_not_admitted` before it is dispatched. Declaring
//! `flow-scopes/v1` promises the daemon that the module never treats a flow
//! as its owner agent for approvals, writes or grants, and keeping flows to a
//! fixed list of reads keeps that true whatever checks the module's other
//! surfaces make. Flows cannot reach the module's agent tools (`ctx_*`).
//! Before either read, [`authorize_caller`] checks that Basal carried the
//! call and that the daemon stamped its scope as owned and authorized by
//! Basal, which registers and approves flows.
//! Both reads also require the stamped agent to be the project's unique live
//! head, just as when the bus addresses a notice. A read outside that scope
//! receives `event_not_visible`, the same refusal as an unknown key.

use std::future::Future;

use serde_json::{json, Map, Value};
use subc_protocol::call_mode::{derive_call_mode, CallMode};
use subc_protocol::scope::ScopeStamp;
use subc_protocol::{ErrorBody, Principal};

use super::heads::ProjectHeads;
use crate::context_db::ContextDb;

/// The event read.
pub const EVENTS_GET: &str = "events_get";
/// The proposal status read.
pub const STATE: &str = "docs_proposals.state";
/// The only methods a flow-scoped route may call. A new flow op joins this
/// list deliberately.
pub const FLOW_ROUTE_METHODS: &[&str] =
    &[EVENTS_GET, STATE, mc_ports::causes::DIAGNOSTICS_FINDINGS_OP];
/// The module that carries every flow's calls to other modules.
const FLOW_CARRIER: &str = "basal";
/// Basal registers and approves flows, so it owns their scopes and sets their attributes.
const FLOW_SCOPE_OWNERS: &[&str] = &["basal"];

fn reserved(principal: &Principal, module: &str) -> bool {
    matches!(principal, Principal::Reserved { module_id } if module_id == module)
}

/// Whether the daemon bound a route under a flow's scope.
pub fn flow_scoped(scope: Option<&ScopeStamp>) -> bool {
    scope.is_some_and(|scope| scope.attributes.flow_id.is_some())
}

/// The allowed method, or the name to include in a refusal. A tool call
/// (`{"name", "arguments"}`) carries no method and is refused too.
pub fn flow_route_method(request: &Value) -> Result<&'static str, &str> {
    let method = request.get("method").and_then(Value::as_str);
    if let Some(op) = FLOW_ROUTE_METHODS
        .iter()
        .copied()
        .find(|op| Some(*op) == method)
    {
        return Ok(op);
    }
    Err(method
        .or_else(|| request.get("name").and_then(Value::as_str))
        .or_else(|| request.get("kind").and_then(Value::as_str))
        .unwrap_or("(no method)"))
}

pub fn flow_route_refusal(named: &str) -> ErrorBody {
    ErrorBody::new("flow_route_not_admitted", flow_route_refusal_message(named))
}

pub fn flow_route_refusal_message(named: &str) -> String {
    format!("a flow-scoped route may call only {FLOW_ROUTE_METHODS:?}, not `{named}`")
}

/// Admits a route only when the daemon stamped it as a flow's: carried by
/// the flow carrier, under an owner-authorized scope the flow-scope owner
/// made for a flow. Every refusal names the field that failed. With only
/// `flow-scopes/v1` declared the daemon sends no explicit call mode, so the
/// mode is derived from the stamp exactly as the SDK derives it for the bind.
pub fn authorize_caller<'a>(
    method: &str,
    principal: Option<&Principal>,
    scope: Option<&'a ScopeStamp>,
) -> Result<&'a str, String> {
    if !principal.is_some_and(|principal| reserved(principal, FLOW_CARRIER)) {
        return Err(format!(
            "{method} needs the flow carrier reserved:{FLOW_CARRIER}, got {principal:?}"
        ));
    }
    let Some(scope) = scope else {
        return Err(format!("{method} needs a daemon scope stamp"));
    };
    if !FLOW_SCOPE_OWNERS
        .iter()
        .any(|owner| reserved(&scope.owner, owner))
    {
        return Err(format!(
            "{method} needs a scope owned by reserved:{}, got {:?}",
            FLOW_SCOPE_OWNERS.join(" or reserved:"),
            scope.owner
        ));
    }
    if !scope.owner_authorized {
        return Err(format!("{method} needs an owner_authorized scope"));
    }
    let Some(flow_id) = scope.attributes.flow_id.as_deref() else {
        return Err(format!("{method} needs a scope with `flow_id`"));
    };
    let mode = derive_call_mode(Some(scope));
    if mode != CallMode::Flow {
        return Err(format!("{method} needs call mode `flow`, got {mode:?}"));
    }
    Ok(flow_id)
}

fn invalid(field: &str) -> ErrorBody {
    ErrorBody::new("invalid_params", format!("Invalid {field}."))
        .with_detail(json!({"field": field}))
}

fn not_visible() -> ErrorBody {
    ErrorBody::new(
        "event_not_visible",
        "Magic Context published no such event.",
    )
}

fn unavailable() -> ErrorBody {
    ErrorBody::new("store_unavailable", "The memory store could not be read.")
}

pub enum ReadRefusal {
    Request(ErrorBody),
    /// A fixed, log-only reason. Never include request or fleet data here.
    NotAddressed(&'static str),
}

impl From<ErrorBody> for ReadRefusal {
    fn from(error: ErrorBody) -> Self {
        Self::Request(error)
    }
}

impl From<ReadRefusal> for ErrorBody {
    fn from(refusal: ReadRefusal) -> Self {
        match refusal {
            ReadRefusal::Request(error) => error,
            ReadRefusal::NotAddressed(_) => not_visible(),
        }
    }
}

struct ReadScope<'a> {
    agent_id: &'a str,
    heads: ProjectHeads,
}

impl<'a> ReadScope<'a> {
    async fn lookup(
        agent_id: Option<&'a str>,
        heads: impl Future<Output = Result<ProjectHeads, String>>,
    ) -> Result<Self, ReadRefusal> {
        let agent_id = agent_id.ok_or(ReadRefusal::NotAddressed("missing_agent_id"))?;
        let heads = heads
            .await
            .map_err(|_| ReadRefusal::NotAddressed("head_lookup_unavailable"))?;
        Ok(Self { agent_id, heads })
    }

    fn require_recipient(&self, project: &str) -> Result<(), ReadRefusal> {
        match self.heads.unique_head(project) {
            Some(head) if head == self.agent_id => Ok(()),
            Some(_) => Err(ReadRefusal::NotAddressed("different_head")),
            None => Err(ReadRefusal::NotAddressed("no_unique_head")),
        }
    }
}

/// `params` as an object with only `allowed` keys.
fn object<'a>(params: &'a Value, allowed: &[&str]) -> Result<&'a Map<String, Value>, ErrorBody> {
    let object = params.as_object().ok_or_else(|| invalid("params"))?;
    if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(&format!("params.{unknown}")));
    }
    Ok(object)
}

/// One flow request, `{"method", "params"}`, once its route is admitted:
/// the reply in the management envelope, `{"result": ...}`.
pub async fn handle(
    db: Option<&ContextDb>,
    request: &Value,
    agent_id: Option<&str>,
    heads: impl Future<Output = Result<ProjectHeads, String>>,
    is_project_alias: impl Fn(&rusqlite::Connection, &str, &str) -> rusqlite::Result<bool>,
) -> Result<Value, ReadRefusal> {
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("method"))?;
    let params = request.get("params").unwrap_or(&Value::Null);
    let result = match method {
        EVENTS_GET => events_get(db, params, agent_id, heads, is_project_alias).await?,
        STATE => state(db, params, agent_id, heads).await?,
        other => {
            return Err(
                ErrorBody::new("unknown_method", format!("{other} isn't a flow operation")).into(),
            )
        }
    };
    Ok(json!({ "result": result }))
}

/// `events_get {event_key, event_name, version}`.
async fn events_get(
    db: Option<&ContextDb>,
    params: &Value,
    agent_id: Option<&str>,
    heads: impl Future<Output = Result<ProjectHeads, String>>,
    is_project_alias: impl Fn(&rusqlite::Connection, &str, &str) -> rusqlite::Result<bool>,
) -> Result<Value, ReadRefusal> {
    let p = object(params, &["event_key", "event_name", "version"])?;
    let key = p
        .get("event_key")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("params.event_key"))?;
    let name = p
        .get("event_name")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("params.event_name"))?;
    let version = p
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("params.version"))?;
    use crate::dreamer::tasks::keeper::daily_list;
    if name == daily_list::EVENT_NAME && version == u64::from(daily_list::EVENT_VERSION) {
        let scope = ReadScope::lookup(agent_id, heads).await?;
        let event = db
            .ok_or_else(unavailable)?
            .with_connection(|conn| daily_list::by_key(conn, key))
            .map_err(|error| {
                tracing::warn!(target: "mc_module::docs_proposals::flow", %error, "ck-mc: events_get failed");
                unavailable()
            })?
            .ok_or_else(not_visible)?;
        scope.require_recipient(&event.project)?;
        return Ok(json!({
            "body": event.body,
            "digest": event.digest,
            "event_key": key,
            "event_name": daily_list::EVENT_NAME,
            "publication_state": event.publication_state,
        }));
    }
    if name != super::EVENT_NAME || version != u64::from(super::EVENT_VERSION) {
        return Err(not_visible().into());
    }
    let Some((project, id)) = key.rsplit_once(':') else {
        return Err(not_visible().into());
    };
    let Ok(id) = id.parse::<i64>() else {
        return Err(not_visible().into());
    };
    let scope = ReadScope::lookup(agent_id, heads).await?;
    let db = db.ok_or_else(unavailable)?;
    let proposal = db
        .with_connection(|conn| -> rusqlite::Result<_> {
            let Some(proposal) = super::by_id(conn, id)? else {
                return Ok(None);
            };
            // A flow may still hold the original key of a notice that went
            // out before a join. Serve the same bytes and digest under it.
            let visible =
                proposal.project == project || is_project_alias(conn, project, &proposal.project)?;
            Ok(visible.then_some(proposal))
        })
        .map_err(|error| {
            tracing::warn!(target: "mc_module::docs_proposals::flow", %error, "ck-mc: events_get failed");
            unavailable()
        })?
        .ok_or_else(not_visible)?;
    scope.require_recipient(&proposal.project)?;
    Ok(json!({
        "body": proposal.body,
        "digest": super::sha256(proposal.body.as_bytes()),
        "event_key": key,
        "event_name": super::EVENT_NAME,
        "published_at": proposal.published_at,
    }))
}

/// `docs_proposals.state {proposal_id}`.
async fn state(
    db: Option<&ContextDb>,
    params: &Value,
    agent_id: Option<&str>,
    heads: impl Future<Output = Result<ProjectHeads, String>>,
) -> Result<Value, ReadRefusal> {
    let p = object(params, &["proposal_id"])?;
    let id = p
        .get("proposal_id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid("params.proposal_id"))?;
    let scope = ReadScope::lookup(agent_id, heads).await?;
    let db = db.ok_or_else(unavailable)?;
    let store_error = |error| {
        tracing::warn!(target: "mc_module::docs_proposals::flow", method = %STATE, %error, "ck-mc: docs proposal state change failed");
        unavailable()
    };
    let proposal = db
        .with_connection(|conn| super::by_id(conn, id))
        .map_err(store_error)?
        .ok_or_else(not_visible)?;
    scope.require_recipient(&proposal.project)?;
    let proposal = super::refresh(db, proposal).map_err(store_error)?;
    Ok(json!({ "state": proposal.status }))
}
