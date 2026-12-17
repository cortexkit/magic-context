//! Fusiform serves catalog reads as tools and does not require a project or session.

use super::{async_trait, BindIdentity, CallOptions, RouteTarget, RunnerConsumer, SharedConsumer};
use crate::spend::{CatalogRoute, CATALOG_MODULE};
use std::time::Duration;

#[async_trait]
impl CatalogRoute for SharedConsumer {
    async fn read(&self, body: Vec<u8>, timeout: Duration) -> Option<Vec<u8>> {
        let consumer = self.get().await.ok()?;
        RunnerConsumer {
            consumer,
            runtime: &self.runtime,
        }
        .call(
            RouteTarget::ToolProvider {
                module_id: CATALOG_MODULE.to_owned(),
            },
            BindIdentity::new("magic-context", "spend-catalog"),
            body,
            CallOptions {
                timeout,
                ..CallOptions::default()
            },
        )
        .await
        .ok()
    }
}
