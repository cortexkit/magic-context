use std::collections::HashSet;
use std::sync::Arc;

use tokio::sync::OwnedSemaphorePermit;

use super::{AppRead, Command, Replica, SessionRef};
use crate::view_reads::MAX_KEYS;

pub(super) struct Query {
    session: String,
    reply: tokio::sync::oneshot::Sender<Option<HashSet<SessionRef>>>,
    permit: Arc<OwnedSemaphorePermit>,
}

impl AppRead {
    /// Include in-memory installs that may not have any saved session row.
    /// These are identity candidates only, not proof of Setup or authority.
    pub(crate) async fn view_keys(
        &self,
        session: &str,
        permit: &Arc<OwnedSemaphorePermit>,
    ) -> Option<HashSet<SessionRef>> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.tx
            .send(Command::ViewKeys(Query {
                session: session.into(),
                reply,
                permit: permit.clone(),
            }))
            .ok()?;
        result.await.ok().flatten()
    }
}

impl Query {
    pub(super) fn answer(self, replica: &Replica) {
        let Self {
            session,
            reply,
            permit: _permit,
        } = self;
        if reply.is_closed() || replica.load_failed {
            return;
        }
        let mut keys = HashSet::new();
        for key in replica
            .known
            .iter()
            .chain(replica.snapshots.keys())
            .chain(replica.cache.checkpoints.iter())
            .chain(
                replica
                    .apps
                    .projects
                    .values()
                    .flat_map(|project| project.sessions.iter()),
            )
        {
            if reply.is_closed() {
                return;
            }
            if key.session != session {
                continue;
            }
            keys.insert(key.clone());
            if keys.len() > MAX_KEYS {
                return;
            }
        }
        let _ = reply.send(Some(keys));
    }
}
