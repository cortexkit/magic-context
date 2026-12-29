//! Calls to the routing provider over the daemon connection.

use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use serde_json::json;

use super::SubcRunnerClient;
use crate::routing::{RouteError, Router};

impl Router for SubcRunnerClient {
    async fn cost_nothing_extra(&self) -> Option<bool> {
        let (consumer, module_id) = self.routing_provider().await.ok()?;
        self.routing_capabilities
            .cost_nothing_extra(
                &module_id,
                consumer.current_epoch(),
                Self::route_call_on(&consumer, &module_id, "role.describe", &json!({})),
            )
            .await
    }

    async fn spend_limit_status(&self) -> crate::spend::limit_status::Status {
        self.read_spend_limit_status().await
    }

    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, RouteError> {
        let (consumer, module_id) = self.routing_provider().await?;
        let restricted = request.cost.is_some();
        // Use the same routing provider for discovery and selection. A runner's
        // declaration does not authorize fields on a request to routing.
        let request = self
            .routing_capabilities
            .select_request(
                &module_id,
                consumer.current_epoch(),
                request,
                Self::route_call_on(&consumer, &module_id, "role.describe", &json!({})),
            )
            .await;
        if restricted && request.cost.is_none() {
            return Err(RouteError {
                code: "routing_unavailable".into(),
                message: "routing does not declare cost_nothing_extra".into(),
                detail: None,
            });
        }
        Self::route_call_on(&consumer, &module_id, "route.select", &request).await
    }

    async fn report(&self, request: ReportRequest) {
        if let Err(error) = self.report_answer(request).await {
            tracing::warn!(target: "mc_module::transport", %error, "ck-mc: route.report failed");
        }
    }

    async fn report_answer(&self, request: ReportRequest) -> Result<(), RouteError> {
        self.route_call("route.report", &request).await.map(drop)
    }
}
