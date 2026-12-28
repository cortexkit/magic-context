//! The client port for Entorhinal's role leases.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// One notice of a role's watch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// Whether this computer may act for the role.
    pub holding: bool,
    /// The role's ownership generation. Entorhinal raises it each time the
    /// role changes hands, so a newer holder's changes carry a larger one.
    pub gen: u64,
    /// When Entorhinal issued the notice, on its monotonic clock.
    pub issued_at_ms: u64,
    /// How long after `issued_at_ms` the holder may act.
    pub valid_for_ms: u64,
    /// The notice's sequence number, which its acknowledgement names.
    pub seq: u64,
    /// Another computer asked for the role.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handback: bool,
}

impl Notice {
    /// The end of the acting window, on the monotonic clock: fixed by when
    /// Entorhinal issued the notice, not by when it arrived.
    pub fn deadline_ms(&self) -> u64 {
        self.issued_at_ms.saturating_add(self.valid_for_ms)
    }
}

/// Entorhinal refused a request, or could not be reached (`unavailable`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseError {
    pub code: String,
    pub message: String,
}

impl LeaseError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            code: "unavailable".to_owned(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Where a run opens its roles' watches.
#[async_trait]
pub trait RoleLeases: Send + Sync {
    /// Open the `role.lease {role}` watch.
    async fn watch(&self, role: &str) -> Result<Watch, LeaseError>;
}

/// One open watch: its notices, and the route it was opened on, which its
/// acknowledgements and yields must use. Dropping the notices closes the
/// watch, which releases the role.
pub struct Watch {
    pub notices: Box<dyn Notices>,
    pub route: Arc<dyn LeaseRoute>,
}

/// The notices of one watch, in order.
#[async_trait]
pub trait Notices: Send {
    /// The next notice; `Some(Err)` when the watch ended on a refusal, and
    /// `None` once it has ended. Dropping the future before it is ready
    /// loses nothing: the notice it would have returned comes from the next
    /// call.
    async fn next(&mut self) -> Option<Result<Notice, LeaseError>>;
}

/// Requests on the route a watch was opened on.
#[async_trait]
pub trait LeaseRoute: Send + Sync {
    /// `role.lease.ack {role, seq}`: acknowledge the notice numbered `seq`.
    async fn ack(&self, seq: u64) -> Result<(), LeaseError>;

    /// `role.lease.yield {role, gen}`: offer the role, held at `gen`, to the
    /// computer that asked for it. `true` when it is handed over, `false`
    /// when that computer withdrew its request.
    async fn yield_role(&self, gen: u64) -> Result<bool, LeaseError>;
}

/// A process that can't reach Entorhinal: every watch is refused, so no
/// run starts. The module's client supplies the live one.
pub struct NoEntorhinal;

#[async_trait]
impl RoleLeases for NoEntorhinal {
    async fn watch(&self, _: &str) -> Result<Watch, LeaseError> {
        Err(LeaseError::unavailable(
            "this process has no route to Entorhinal",
        ))
    }
}
