//! What Magic Context asks a tool provider on behalf of a child session it is
//! about to create: the provider's description and its tool catalogs.

use cortexkit_role_tool_provider::catalog::{CatalogAnswer, CatalogRequest};
use cortexkit_role_tool_provider::describe::RoleDescribe;
use cortexkit_role_tool_provider::ops;

use super::*;

/// The host family a tool provider's bind identity names for a session a
/// runner hosts.
const RUNNER_HOST_FAMILY: &str = "runner";

impl SubcRunnerClient {
    pub(super) async fn describe_provider(
        &self,
        child: &Child,
        provider: &str,
    ) -> Result<RoleDescribe, ClientError> {
        let reply = self
            .provider_read(child, provider, ops::ROLE_DESCRIBE, &json!({}), call_error)
            .await?;
        // A reply that isn't a description must not pass for one that lists
        // no capabilities.
        serde_json::from_slice(&reply)
            .map_err(|error| ClientError::new(format!("{} answer: {error}", ops::ROLE_DESCRIBE)))
    }

    pub(super) async fn fetch_catalog(
        &self,
        child: &Child,
        provider: &str,
        request: &CatalogRequest,
        map_error: fn(&str, &subc_client_rs::CallError) -> ClientError,
    ) -> Result<CatalogAnswer, ClientError> {
        let reply = self
            .provider_read(child, provider, ops::TOOL_CATALOG, request, map_error)
            .await?;
        // A tool provider's answer is the bare object, never wrapped.
        decode_tool_catalog(&reply)
    }

    /// One read from `provider` with the scope and session the runner fetches
    /// the plan's tool items with, so both get the same answer. A tool provider
    /// binds a route by host family, not by the runner's or Magic Context's
    /// module id, and a session a runner hosts binds as `runner` (AFT, the fleet's
    /// code-tools provider, refuses an unknown family with
    /// `config_divergence`). Unscoped, AFT has no project folder for the
    /// route and refuses the catalog (`project_required`).
    async fn provider_read<P: Serialize>(
        &self,
        child: &Child,
        provider: &str,
        op: &str,
        params: &P,
        map_error: fn(&str, &subc_client_rs::CallError) -> ClientError,
    ) -> Result<Vec<u8>, ClientError> {
        let root = child.project_root.as_deref().ok_or_else(|| {
            ClientError::new(format!("{op}: the run has no project folder to read in"))
        })?;
        let scope = self
            .child_scopes
            .for_child(root)
            .await
            .map_err(|error| ClientError::new(format!("{op}: child scope: {error}")))?;
        let provider = SessionRef::new(
            provider.to_owned(),
            RUNNER_HOST_FAMILY.to_owned(),
            child.session.session.clone(),
        );
        self.call_raw_with_error(
            &provider,
            (
                cortexkit_role_tool_provider::ROLE,
                cortexkit_role_tool_provider::VERSION,
            ),
            op,
            params,
            Some(scope),
            map_error,
            None,
        )
        .await
    }
}
