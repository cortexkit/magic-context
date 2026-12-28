//! The tool provider a code-reading run reads with, and how it is asked.
//!
//! A reviewing child works through text nobody has checked, unattended. A
//! plain `reader` may read any path on the computer and open web addresses,
//! so such a text could make the child read a private file and send it away
//! inside an address. A provider that can confine a reader to the project
//! folder is therefore always asked to.
//!
//! The runner fetches the plan's tool item again by itself. The parameters
//! are kept here in one place, because a difference between Magic Context's
//! own request and the item would hand the child open tools, or tools that
//! don't match the plan's composition.

use cortexkit_role_tool_provider::catalog::{CatalogAnswer, CatalogRequest, SystemTextItem};
use serde_json::{json, Map, Value};
use tokio::time::Instant;

use super::{provider_wait, reader_preset};
use crate::client::{Child, ClientError, RunnerClient};

/// The `role.describe` capability of a provider that can confine its reader
/// to local files below the child's project folder.
pub(crate) const CONFINE_CAPABILITY: &str = "tool-catalog-confine-reader/v1";

/// A provider chosen for one dreamer run. The run's children share it, so
/// the provider describes itself once for all of them. It isn't kept for the
/// next run: a provider that restarted since may be another build, and an
/// old "can't confine" would leave its reader open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reader {
    provider: String,
    params: Map<String, Value>,
}

impl Reader {
    /// Ask `provider` what it can do. A provider that can't be asked is an
    /// error, never one without the capability: it might have confined the
    /// reader.
    pub(super) async fn describe<C: RunnerClient>(
        client: &C,
        child: &Child,
        provider: &str,
    ) -> Result<Self, ClientError> {
        let described = client.provider_describe(child, provider).await?;
        let mut params = Map::new();
        if described
            .capabilities
            .iter()
            .any(|capability| capability == CONFINE_CAPABILITY)
        {
            params.insert("confine".into(), json!("root"));
        }
        Ok(Self {
            provider: provider.to_owned(),
            params,
        })
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub(super) fn is_confined(&self) -> bool {
        !self.params.is_empty()
    }

    /// The plan's tool item for this reader, which the runner fetches.
    pub(crate) fn item(&self) -> Value {
        json!({"params": self.params, "preset": reader_preset(), "provider": self.provider})
    }

    fn request(&self) -> CatalogRequest {
        let mut request = CatalogRequest::default().with_preset(reader_preset());
        request.params.clone_from(&self.params);
        request
    }

    /// The reader's tools for `child`, waiting at most until `deadline` for a
    /// provider that can't confine yet.
    pub(crate) async fn catalog<C: RunnerClient>(
        &self,
        client: &C,
        child: &Child,
        deadline: Option<Instant>,
    ) -> Result<CatalogAnswer, ClientError> {
        let request = self.request();
        provider_wait::for_confinement(deadline, || {
            client.tool_catalog(child, &self.provider, &request)
        })
        .await
    }

    /// [`Self::catalog`], with the provider's guidance text on its tools. The
    /// text takes no `confine` of its own: it describes the tools served.
    pub(crate) async fn guided_catalog<C: RunnerClient>(
        &self,
        client: &C,
        child: &Child,
        deadline: Option<Instant>,
    ) -> Result<CatalogAnswer, ClientError> {
        let request = self
            .request()
            .with_system_text(SystemTextItem::default().with_preset(reader_preset()));
        provider_wait::for_confinement(deadline, || {
            client.lab_tool_catalog(child, &self.provider, &request)
        })
        .await
    }

    /// A reader of a provider that can't confine.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open(provider: &str) -> Self {
        Self {
            provider: provider.to_owned(),
            params: Map::new(),
        }
    }
}

#[cfg(test)]
#[path = "reader_tests.rs"]
mod tests;
