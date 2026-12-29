//! Ask the budget owner for the current limits, not for authority to spend.

use super::*;
use crate::spend::limit_status::Status;

const TIMEOUT: Duration = Duration::from_secs(5);
const METHOD: &str = "spend.limits.status";

impl SubcRunnerClient {
    pub(in crate::transport) async fn read_spend_limit_status(&self) -> Status {
        tokio::time::timeout(TIMEOUT, self.spend_limit_status_on_wire())
            .await
            .unwrap_or(Status::Unavailable)
    }

    async fn spend_limit_status_on_wire(&self) -> Status {
        let Ok(consumer) = self.consumer().await else {
            return Status::Unavailable;
        };
        let provider = consumer
            .consumer
            .find_provider(cortexkit_role_budget::LIMITS_KNOWN_CAPABILITY)
            .await;
        if provider
            .as_ref()
            .ok()
            .and_then(|provider| super::tracker_of(provider.clone()))
            == Some(CatalogAnswer::CompleteWithoutProvider)
        {
            return Status::TrackerAbsent;
        }
        let Ok(subc_client_rs::CapabilityProvider::Running(module_id)) = provider else {
            return Status::Unavailable;
        };
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface { module_id },
                BindIdentity::new("magic-context", "spend"),
                wire::encode(METHOD, &json!({})),
                CallOptions {
                    timeout: TIMEOUT,
                    ..self.consumer.spend.clone()
                },
            )
            .await;
        match reply {
            Ok(bytes) => Status::from_reply(&bytes),
            Err(_) => Status::Unavailable,
        }
    }
}
