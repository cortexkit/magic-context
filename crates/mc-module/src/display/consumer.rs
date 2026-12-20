use std::sync::Arc;

use subc_client_rs::{CallError, CallOptions, CatalogEntry, SubcConsumer};
use subc_protocol::{BindIdentity, RouteTarget};

use super::SubcRunnerClient;

/// Keep SDK reconnects on the module runtime: the same connection carries
/// lease ACKs, even when a caller runs on a different runtime.
pub(crate) struct RunnerConsumer<'a> {
    pub(super) consumer: &'a Arc<SubcConsumer>,
    pub(super) runtime: &'a crate::dreamer::runtime::OnRuntime,
}

impl RunnerConsumer<'_> {
    pub(super) fn current_epoch(&self) -> u64 {
        self.consumer.current_epoch()
    }

    pub(crate) async fn on_wire<T, F>(
        &self,
        operation: impl FnOnce(Arc<SubcConsumer>) -> F,
    ) -> Result<T, CallError>
    where
        F: std::future::Future<Output = Result<T, CallError>> + Send + 'static,
        T: Send + 'static,
    {
        self.runtime
            .run(operation(Arc::clone(self.consumer)))
            .await
            .map_err(|error| CallError::OutcomeUnknown(Box::new(error)))?
    }

    pub(super) async fn call(
        &self,
        target: RouteTarget,
        identity: BindIdentity,
        body: Vec<u8>,
        options: CallOptions,
    ) -> Result<Vec<u8>, CallError> {
        self.on_wire(|consumer| async move { consumer.call(target, identity, body, options).await })
            .await
    }
}

impl SubcRunnerClient {
    /// The connection to the daemon, made on first use.
    pub(crate) async fn consumer(&self) -> Result<RunnerConsumer<'_>, String> {
        Ok(RunnerConsumer {
            consumer: self.consumer.get().await?,
            runtime: &self.consumer.runtime,
        })
    }

    pub(crate) async fn catalog_modules(&self) -> Result<Vec<CatalogEntry>, String> {
        let consumer = self.consumer().await?;
        let catalog = consumer
            .on_wire(|consumer| async move { consumer.catalog_list().await })
            .await
            .map_err(|error| format!("{error:?}"))?;
        Ok(catalog.modules)
    }
}
