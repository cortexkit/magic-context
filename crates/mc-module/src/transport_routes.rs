//! Admission to the shared consumer's chat routes.

use std::future::Future;

use subc_client_rs::CallError;

use super::route_ledger::ChatRoute;
use super::{
    Arc, BindIdentity, CallOptions, RouteTarget, RunnerConsumer, SharedConsumer, SubcConsumer,
};

impl RunnerConsumer<'_> {
    /// Keep a unary call admitted through route opening, retries and the
    /// response. A chat subscription would need to retain admission for its
    /// whole lifetime, not just for the call that starts it.
    pub(super) async fn on_chat_route<T, F>(
        &self,
        shared: &SharedConsumer,
        route: ChatRoute,
        operation: impl FnOnce(Arc<SubcConsumer>) -> F + Send + 'static,
    ) -> Result<T, CallError>
    where
        F: Future<Output = Result<T, CallError>> + Send + 'static,
        T: Send + 'static,
    {
        let ledger = shared.chat_routes.clone();
        self.on_wire(|consumer| async move {
            let _route = ledger.take(consumer.clone(), route).await;
            operation(consumer).await
        })
        .await
    }

    pub(super) async fn call_chat(
        &self,
        shared: &SharedConsumer,
        target: RouteTarget,
        identity: BindIdentity,
        body: Vec<u8>,
        options: CallOptions,
    ) -> Result<Vec<u8>, CallError> {
        if fixed_binding(&identity, &options) {
            return self.call(target, identity, body, options).await;
        }
        let route = ChatRoute::new(
            target.clone(),
            identity.clone(),
            options.scope.clone(),
            &options,
            None,
        );
        self.on_chat_route(shared, route, |consumer| async move {
            consumer.call(target, identity, body, options).await
        })
        .await
    }
}

// Some chat calls use the module's harness and no role versions. If a chat id
// is also a fixed bind label, do not reap a route that module work could share.
fn fixed_binding(identity: &BindIdentity, options: &CallOptions) -> bool {
    options.scope.is_none()
        && options
            .role_versions
            .as_ref()
            .is_none_or(|roles| roles.is_empty())
        && ((identity.harness == "magic-context"
            && matches!(
                identity.session.as_str(),
                "spend"
                    | "spend-catalog"
                    | "routing"
                    | "dreamer"
                    | "dreamer-lease"
                    | "personal-tasks"
                    | "embedding"
                    | "catalog"
                    | "fleet-epoch"
                    | "hub-join-status"
                    | "hub-join-history"
                    | "hub-move-status"
                    | "agent-data"
                    | "docs-proposal"
                    | "workspace-members"
                    | "legacy-projects"
                    | "dreamer-project-registry"
                    | "dreamer-project-pack"
            ))
            || (identity.harness == super::MODULE_LEVEL_HARNESS && identity.session.is_empty()))
}

impl SharedConsumer {
    pub(super) fn chat_route_counts(&self) -> (usize, u64) {
        self.cell
            .get()
            .map_or((0, 0), |consumer| self.chat_routes.counts(consumer))
    }
}
