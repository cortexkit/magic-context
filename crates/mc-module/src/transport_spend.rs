//! The way to the Spending Tracker: what paid work costs, and whether it may start.

use cortexkit_role_budget::CatalogAnswer;

use super::*;

#[path = "transport_spend_status.rs"]
mod status;

#[async_trait]
impl crate::spend::Route for SharedConsumer {
    async fn push(&self, body: Vec<u8>) -> crate::spend::Delivery {
        use crate::spend::Delivery;
        match self.spend_call(body, crate::spend::PUSH_TIMEOUT).await {
            Ok(bytes) => Delivery::reply(&bytes),
            Err(error)
                if error
                    .established_refusal()
                    .is_some_and(|body| body.code == "malformed") =>
            {
                Delivery::Dropped("malformed")
            }
            Err(_) => Delivery::Retry,
        }
    }
}

#[async_trait]
impl crate::spend::BudgetRoute for SharedConsumer {
    async fn call(
        &self,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, crate::spend::RouteFailure> {
        use crate::spend::RouteFailure;
        self.spend_call(body, timeout).await.map_err(|error| {
            // Only the daemon's route-open refusal proves there is no tracker.
            // Installed but down is `target_unavailable` or `module_warming`.
            if matches!(error.not_sent_cause(), Some(subc_client_rs::NotSentCause::RouteOpenRefused { code })
                if code == subc_protocol::error_codes::UNKNOWN_MODULE)
                && error.never_forwarded() == Some(true)
            {
                RouteFailure::NotInstalled
            } else if let Some(what) = error
                .established_refusal()
                .and_then(|body| crate::spend::too_old(&body.code, body.detail.as_ref()))
            {
                RouteFailure::TooOld(what)
            } else {
                RouteFailure::Unavailable
            }
        })
    }

    async fn tracker(&self) -> Option<CatalogAnswer> {
        let provider = self
            .get()
            .await
            .ok()?
            .find_provider(cortexkit_role_budget::LIMITS_KNOWN_CAPABILITY)
            .await;
        tracker_of(provider.ok()?)
    }
}

/// Whether a tracker that says when no limit applies is installed, also while
/// it doesn't run. None when the service can't say.
fn tracker_of(provider: subc_client_rs::CapabilityProvider) -> Option<CatalogAnswer> {
    use subc_client_rs::CapabilityProvider;

    match provider {
        CapabilityProvider::Running(_) | CapabilityProvider::Away(_) => {
            Some(CatalogAnswer::LimitsKnown)
        }
        // The budget contract says a stopped tracker keeps its declaration,
        // while a failed or stopped module that never declared never kept a limit.
        CapabilityProvider::NotOffered => Some(CatalogAnswer::CompleteWithoutProvider),
        // It never lists a stopped tracker, so waiting would never end.
        CapabilityProvider::OlderService => Some(CatalogAnswer::Legacy),
        _ => None,
    }
}

#[cfg(test)]
#[path = "transport_spend_catalog_tests.rs"]
mod catalog_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use subc_client_rs::CapabilityProvider;

    /// Every route to the tracker says that we read the member `limits` of its
    /// answers; without that the tracker leaves it out.
    #[test]
    fn calls_to_the_tracker_say_that_we_read_its_limits_member() {
        let consumer = SharedConsumer::to("unused".into());
        assert_eq!(consumer.spend.consumer_capabilities(), ["limits-known/v1"]);
    }

    #[test]
    fn a_tracker_that_does_not_run_is_still_installed() {
        for (provider, tracker) in [
            (
                CapabilityProvider::Running("astrocyte".into()),
                Some(CatalogAnswer::LimitsKnown),
            ),
            (
                CapabilityProvider::Away(Vec::new()),
                Some(CatalogAnswer::LimitsKnown),
            ),
            (
                CapabilityProvider::NotOffered,
                Some(CatalogAnswer::CompleteWithoutProvider),
            ),
            (
                CapabilityProvider::OlderService,
                Some(CatalogAnswer::Legacy),
            ),
            (CapabilityProvider::Unknown, None),
        ] {
            assert_eq!(tracker_of(provider.clone()), tracker, "{provider:?}");
        }
    }
}
