use std::{
    future::{poll_fn, Future},
    pin::pin,
    task::Poll,
    time::Duration,
};

use cortexkit_role_tool_display::DisplayLimits;
use serde::{Deserialize, Serialize};
use subc_client_rs::{async_trait, CallOptions, CatalogEntry, RetryBackoff};
use subc_control::RouteTargetPin;
use subc_protocol::{BindIdentity, RouteTarget};

use crate::transport::SubcRunnerClient;

use super::discovery::Target;

pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Serialize)]
pub(super) struct Request<'a, A> {
    pub(super) name: &'a str,
    pub(super) arguments: A,
}

#[derive(Deserialize)]
pub(super) struct Description {
    pub(super) tool_display: DisplayLimits,
}

/// Checked on the wire runtime before each poll of the pinned SDK call.
pub(super) type SendCheck = Box<dyn Fn() -> bool + Send>;

pub(super) async fn guarded_send<T>(
    admit: SendCheck,
    operation: impl Future<Output = T>,
) -> Option<T> {
    let mut operation = pin!(operation);
    poll_fn(move |cx| {
        // The SDK can park before it queues a request. Don't resume it after
        // invalidation; a request already handed off cannot be recalled here.
        if !admit() {
            return Poll::Ready(None);
        }
        operation.as_mut().poll(cx).map(Some)
    })
    .await
}

#[async_trait]
pub(super) trait Wire: Send + Sync {
    async fn catalog(&self) -> Option<Vec<CatalogEntry>>;
    async fn call(&self, target: &Target, body: Vec<u8>, admit: SendCheck) -> Option<Vec<u8>>;
}

pub(super) fn pinned_route(
    target: &Target,
) -> (RouteTarget, BindIdentity, RouteTargetPin, CallOptions) {
    (
        RouteTarget::ToolProvider {
            module_id: target.module_id.clone(),
        },
        BindIdentity::new("magic-context", "display-views"),
        target.pin.clone(),
        CallOptions {
            timeout: IO_TIMEOUT,
            route_retry_deadline: IO_TIMEOUT,
            route_retry: RetryBackoff {
                max_attempts: 1,
                ..RetryBackoff::default()
            },
            role_versions: Some(
                [(
                    cortexkit_role_tool_provider::ROLE.to_owned(),
                    cortexkit_role_tool_provider::VERSION.to_owned(),
                )]
                .into(),
            ),
            ..CallOptions::default()
        },
    )
}

#[async_trait]
impl Wire for SubcRunnerClient {
    async fn catalog(&self) -> Option<Vec<CatalogEntry>> {
        self.catalog_modules().await.ok()
    }

    async fn call(&self, target: &Target, body: Vec<u8>, admit: SendCheck) -> Option<Vec<u8>> {
        let consumer = self.consumer().await.ok()?;
        let (target, identity, pin, options) = pinned_route(target);
        consumer
            .on_wire(|consumer| async move {
                guarded_send(
                    admit,
                    consumer.call_with_target_pin(target, identity, pin, body, options),
                )
                .await
                .transpose()
            })
            .await
            .ok()?
    }
}
