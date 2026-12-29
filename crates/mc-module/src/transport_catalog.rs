//! Catalog calls that don't require a project or session identity.

use super::{
    async_trait, BindIdentity, CallOptions, EstablishedRefusal, RouteTarget, RunnerConsumer,
    SharedConsumer, SubcRunnerClient,
};
use crate::client::EntorhinalRefusal;
use crate::spend::{CatalogReadFailure, CatalogRoute, CATALOG_MODULE};
use std::time::Duration;

#[async_trait]
impl CatalogRoute for SharedConsumer {
    async fn read(&self, body: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, CatalogReadFailure> {
        let consumer = self
            .get()
            .await
            .map_err(|_| CatalogReadFailure::Unavailable)?;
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
        .map_err(|error| match error {
            subc_client_rs::CallError::Module(body) => {
                CatalogReadFailure::refused(&body.code, body.detail)
            }
            _ => CatalogReadFailure::Unavailable,
        })
    }
}

impl SubcRunnerClient {
    /// Entorhinal admits this module by its reserved principal and declared
    /// catalog capability. The bind identity labels the call, not its authority.
    pub(super) async fn entorhinal_catalog(
        &self,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        #[cfg(test)]
        if let Some(test) = &self.test_entorhinal {
            return test.call(body).await;
        }
        let consumer = self.consumer().await.ok()?;
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: "entorhinal".to_owned(),
                },
                BindIdentity::new("magic-context", "catalog"),
                body,
                CallOptions {
                    timeout: crate::memory_pack_service::entorhinal_packs::READ_DEADLINE,
                    ..CallOptions::default()
                },
            )
            .await;
        match reply {
            Ok(bytes) => Some(Ok(bytes)),
            Err(error) => error.established_refusal().map(|body| {
                Err(EntorhinalRefusal {
                    code: body.code.clone(),
                    message: body.message.clone(),
                    detail: body.detail.clone(),
                })
            }),
        }
    }
}
