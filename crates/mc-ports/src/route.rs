//! What a call's route says about the session it concerns. Every op a runner
//! calls arrives on a route bound to one session, and every fact that decides
//! whose data a call reaches comes from that route, never from the request
//! body, which the caller could forge:
//! - the runner is the module the daemon attests for the route;
//! - the session is the identity the route is bound to;
//! - the project is the daemon's scope stamp on the route.

use cortexkit_role_compaction::read::SessionRef;
use std::sync::Arc;
use subc_protocol::{scope::ScopeStamp, Principal};

pub const PERSONAL_OWNER: &str = "thalamus-harness";

/// The daemon's identity and attribution for a chat's own scope at Setup.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChatScope {
    pub owner: Principal,
    pub scope_ref: String,
    pub scope_epoch: u64,
    pub agent_id: Option<String>,
    pub project_id: Option<String>,
    pub owner_authorized: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub personal: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub personal_worker: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl ChatScope {
    pub fn from_stamp(stamp: &ScopeStamp) -> Self {
        Self {
            owner: stamp.owner.clone(),
            scope_ref: stamp.scope_ref.clone(),
            scope_epoch: stamp.scope_epoch,
            agent_id: Self::paying_agent(stamp).map(str::to_owned),
            project_id: stamp.project_id.clone(),
            owner_authorized: stamp.owner_authorized,
            personal: Self::personal_stamp(stamp),
            personal_worker: Self::personal_stamp(stamp)
                && stamp.kind == subc_protocol::scope::ScopeKind::Worker,
            session_id: None,
        }
    }

    /// For a chat of the person's own app that was moved here and hasn't been
    /// opened yet. No scope exists for it, so it has no reference; its first
    /// Setup puts the daemon's stamp in this place. Without the mark that
    /// Setup would look like a chat of an agent turning personal, which drops
    /// the prepared view.
    pub fn personal_before_setup(project_id: Option<String>) -> Self {
        Self {
            owner: Principal::Reserved {
                module_id: PERSONAL_OWNER.into(),
            },
            scope_ref: String::new(),
            scope_epoch: 0,
            agent_id: None,
            project_id,
            owner_authorized: false,
            personal: true,
            personal_worker: false,
            session_id: None,
        }
    }

    pub fn paying_agent(stamp: &ScopeStamp) -> Option<&str> {
        if Self::personal_stamp(stamp) {
            return None;
        }
        stamp
            .attributes
            .agent_id
            .as_deref()
            .or(stamp.attributes.on_behalf_of_agent.as_deref())
    }

    pub fn personal_stamp(stamp: &ScopeStamp) -> bool {
        stamp.attributes.personal == Some(true)
    }

    pub fn attested(&self) -> bool {
        self.owner_authorized || self.agent_id.is_some()
    }
}

/// A session's project: the id its memories and notes are kept under, and
/// the folder its docs and configuration are read from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Project {
    pub id: String,
    pub root: String,
}

/// The session a route is bound to, and its project when the route's scope
/// names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub session: SessionRef,
    pub project: Option<Project>,
    /// The scope's folder. Core may stamp a folder without a project id (while
    /// the project registry is unreachable, or for a checkout outside every
    /// registered project); such
    /// a session has no project, but its configuration and its summarizer's
    /// child sessions still use this folder. Equal to `project.root` when
    /// both are stamped.
    pub workdir: Option<String>,
    /// The agent the scope works for, when it names one. It picks the
    /// memory profile the agent pins; attribution only, never
    /// authority.
    pub agent_id: Option<String>,
    /// Spending attribution can name a worker's Fonso without giving the
    /// worker that Fonso's memory profile.
    pub paying_agent: Option<String>,
    pub chat_scope: Option<Arc<ChatScope>>,
}

impl Route {
    pub fn personal(&self) -> bool {
        self.chat_scope.as_ref().is_some_and(|scope| scope.personal)
    }

    pub fn personal_worker(&self) -> bool {
        self.chat_scope
            .as_ref()
            .is_some_and(|scope| scope.personal && scope.personal_worker)
    }

    pub fn spend_owner(&self) -> crate::spend::Owner {
        if self.personal() {
            return crate::spend::Owner::personal();
        }
        let project = self
            .chat_scope
            .as_ref()
            .and_then(|scope| scope.project_id.as_deref())
            .or_else(|| self.project.as_ref().map(|project| project.id.as_str()));
        crate::spend::Owner::new(project, self.paying_agent.as_deref())
    }
}

/// Memory belongs to the project the runner names for the chat, by its root
/// folder. The chat's working folder is used only when no project is named.
pub fn memory_folder<'a>(
    project: Option<&'a Project>,
    workdir: Option<&'a str>,
) -> Option<&'a str> {
    project.map(|project| project.root.as_str()).or(workdir)
}
