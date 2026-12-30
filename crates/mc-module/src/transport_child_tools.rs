//! Scoped calls for Magic Context's side chats: dispatch and follow on the
//! runner, and tool discovery with the same scope as the runner will use.

use cortexkit_role_tool_provider::catalog::{CatalogAnswer, CatalogRequest};
use cortexkit_role_tool_provider::describe::RoleDescribe;
use cortexkit_role_tool_provider::ops;

use super::*;
use crate::child_scopes::ChildUse;

/// The host family a tool provider's bind identity names for a session a
/// runner hosts.
const RUNNER_HOST_FAMILY: &str = "runner";

fn scope_refusal(method: &str, error: crate::child_scopes::ScopeError) -> ClientError {
    ClientError::refused(
        error.code,
        format!("{method}: child scope: {}", error.message),
    )
}

impl crate::module::side_chat_releases::ReleaseClient for SubcRunnerClient {
    async fn release_side_chat(&self, chat: &SessionRef) -> Result<(), ClientError> {
        use cortexkit_role_llm_runner::{
            capabilities::SESSION_RETENTION,
            describe::RoleDescribe,
            session_retention::{ReleaseReply, ReleaseRequest, ReleaseState},
        };

        // A previous describe cannot tell us whether the runner is still
        // registered. Failure to reach it must not settle a pending release.
        let describe: RoleDescribe = self
            .call(chat, LLM_RUNNER_ROLE, ops::ROLE_DESCRIBE, &json!({}))
            .await?;
        if !describe.declares(SESSION_RETENTION) {
            return Ok(());
        }
        // The daemon attests the same module principal that made the first
        // send. The chat's billing scope can already have ended.
        let reply: ReleaseReply = self
            .call(
                chat,
                LLM_RUNNER_ROLE,
                cortexkit_role_llm_runner::ops::SESSION_RELEASE,
                &ReleaseRequest::new(),
            )
            .await?;
        match reply.state {
            ReleaseState::Pending | ReleaseState::Deleted | ReleaseState::Absent => Ok(()),
            _ => Err(ClientError::new("runner returned an unknown release state")),
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn the_unscoped_observer_cannot_dispatch_a_send() {
    let dir = tempfile::tempdir().unwrap();
    let client = SubcRunnerClient::new(
        dir.path().join("no-daemon"),
        Arc::new(ChildScopes::new("magic-context")),
    );
    let child = Child {
        session: SessionRef::new("broca", "test", "side-chat"),
        project_root: None,
        payer: crate::client::Payer::Unnamed,
    };
    let error = client
        .child_observe_unscoped::<_, Value>(&child, "session.send", &json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_deref(), Some("unsupported"));
    assert!(error.message.contains("only a result or receipt"));
}

impl SubcRunnerClient {
    pub(super) async fn scoped_child_send_status(
        &self,
        child: &Child,
        request: &SendStatusRequest,
    ) -> Option<Result<SendStatusReply, ClientError>> {
        let receipt = self.child_call(
            child,
            cortexkit_role_llm_runner::ops::SESSION_SEND_STATUS,
            request,
        );
        if self.child_is_linked(child).await {
            // A linked chat may be readable only on an already-open route.
            // Do not hide its scope refusal behind a separate describe probe.
            let reply = receipt.await;
            if let Ok(receipt) = &reply {
                self.note_child_receipt(child, receipt).await;
            }
            return Some(reply);
        }
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        let declared = self
            .child_capabilities()
            .send_status(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await;
        match declared {
            Some(false) => None,
            None => Some(Err(ClientError::new("send status capability is unknown"))),
            Some(true) => Some(receipt.await),
        }
    }

    pub(super) async fn note_child_receipt(&self, child: &Child, receipt: &SendStatusReply) {
        if receipt.state == cortexkit_role_llm_runner::send::states::NOT_DELIVERED {
            self.child_scopes
                .finish_link(
                    &child.session,
                    receipt.reason.as_deref() == Some("billing_owner_changed"),
                )
                .await;
        }
    }

    pub(super) async fn note_finished_child(&self, child: &Child, result: &RunResult) {
        use cortexkit_role_llm_runner::run::states;
        if matches!(
            result.state.as_str(),
            states::COMPLETED | states::ERROR | states::CANCELLED
        ) {
            let payer_changed = result
                .error
                .as_ref()
                .is_some_and(|error| error.provider_code == "billing_owner_changed");
            self.child_scopes
                .finish_link(&child.session, payer_changed)
                .await;
        }
    }

    /// Call the llm-runner using the side chat's scope. If the daemon has
    /// restarted since the last sync, publish the scope and retry once.
    pub(super) async fn child_call<P: Serialize, A: DeserializeOwned>(
        &self,
        child: &Child,
        method: &str,
        params: &P,
    ) -> Result<A, ClientError> {
        let purpose = if method == ops::ROLE_DESCRIBE {
            ChildUse::Preflight
        } else {
            ChildUse::Resume
        };
        Box::pin(self.child_call_unboxed(child, method, params, None, purpose)).await
    }

    /// The call itself lies on the heap. A summary or a nightly send makes a
    /// dozen of them, some while it answers for another, and each caller's
    /// future would otherwise hold room for all of its calls: a run of nested
    /// callers then took more of its thread's stack than there is.
    async fn child_call_unboxed<P: Serialize, A: DeserializeOwned>(
        &self,
        child: &Child,
        method: &str,
        params: &P,
        check: Option<crate::client::DispatchCheck>,
        purpose: ChildUse,
    ) -> Result<A, ClientError> {
        let mut synced_again = false;
        loop {
            let scope = self
                .child_scopes
                .for_session_with_billing(
                    child,
                    purpose,
                    self.new_billing_link(child, purpose).await?,
                )
                .await
                .map_err(|error| scope_refusal(method, error))?;
            #[cfg(test)]
            if let Some(reply) = self.child_call_replies.get(method) {
                check_dispatch(check.as_ref())?;
                return serde_json::from_value(reply.clone())
                    .map_err(|error| ClientError::new(format!("{method} test answer: {error}")));
            }
            match self
                .call_raw_with_error(
                    &child.session,
                    LLM_RUNNER_ROLE,
                    method,
                    params,
                    Some(scope),
                    call_error,
                    check.clone(),
                )
                .await
            {
                Err(error)
                    if !synced_again
                        && !error.outcome_unknown
                        && error.code.as_deref() == Some("scope_not_synced") =>
                {
                    self.child_scopes.forget_sync().await;
                    synced_again = true;
                }
                Err(error)
                    if !error.outcome_unknown
                        && error.code.as_deref() == Some("billing_owner_changed") =>
                {
                    self.child_scopes.finish_link(&child.session, true).await;
                    return Err(error);
                }
                Err(error)
                    if matches!(
                        error.code.as_deref(),
                        Some("scope_parent_pending" | "scope_parent_ended")
                    ) =>
                {
                    // The next scoped observation must ask what became of its
                    // parent, not keep using the last successful description.
                    self.child_scopes.forget_sync().await;
                    return Err(error);
                }
                Err(error) => return Err(error),
                Ok(reply) => {
                    return cortexkit_role_llm_runner::wire::read_reply(&reply)
                        .map_err(|error| ClientError::new(format!("{method} answer: {error:?}")))
                }
            }
        }
    }

    async fn new_billing_link(
        &self,
        child: &Child,
        purpose: ChildUse,
    ) -> Result<bool, ClientError> {
        use crate::client::Payer;
        if !matches!(purpose, ChildUse::FirstSend | ChildUse::ContinueSend)
            || !self.child_scopes.service_links()
        {
            return Ok(false);
        }
        if !matches!(child.payer, Payer::Chat(_) | Payer::UnknownChat(_))
            && !self
                .child_scopes
                .is_linked(&child.session)
                .await
                .map_err(|error| scope_refusal("session.send", error))?
        {
            return Ok(false);
        }
        let epoch = self
            .consumer()
            .await
            .map(|consumer| consumer.current_epoch())
            .unwrap_or_default();
        let declared = self
            .child_capabilities()
            .billing_owner(
                &declarer(&child.session),
                epoch,
                self.call(
                    &child.session,
                    LLM_RUNNER_ROLE,
                    cortexkit_role_llm_runner::ops::ROLE_DESCRIBE,
                    &json!({}),
                ),
            )
            .await;
        if declared.is_none() {
            self.child_scopes.note_payer_wait(child).await;
        }
        declared.ok_or_else(|| {
            ClientError::refused(
                "scope_parent_pending",
                "the side chat's runner has not described its billing capabilities",
            )
        })
    }

    /// The daemon attests ck-mc's module name. The runner uses that name to
    /// check that ck-mc opened the side chat, even if its scope has ended.
    /// Only a result or a receipt may be read this way; nothing can be sent.
    pub(super) async fn child_observe_unscoped<P: Serialize, A: DeserializeOwned>(
        &self,
        child: &Child,
        method: &str,
        params: &P,
    ) -> Result<A, ClientError> {
        if !matches!(
            method,
            cortexkit_role_llm_runner::ops::RUN_RESULT
                | cortexkit_role_llm_runner::ops::SESSION_SEND_STATUS
        ) {
            return Err(ClientError::refused(
                "unsupported",
                "only a result or receipt can be read without the side chat scope",
            ));
        }
        if !self.child_is_linked(child).await {
            return Err(ClientError::refused(
                "unsupported",
                "an unscoped observation is only for a stored linked side chat",
            ));
        }
        self.call(&child.session, LLM_RUNNER_ROLE, method, params)
            .await
    }

    pub(super) async fn dispatch_child(
        &self,
        child: &Child,
        request: SendRequest,
        check: Option<crate::client::DispatchCheck>,
    ) -> Result<SendReply, ClientError> {
        // Named payers are supplied only for creation or replay of the
        // creating send. Fact checks have a `send_id` distinct from the child name.
        let purpose = if request.send_id == child.session.session || !child.payer.is_unnamed() {
            ChildUse::FirstSend
        } else {
            ChildUse::ContinueSend
        };
        let reply: SendReply = Box::pin(self.child_call_unboxed(
            child,
            cortexkit_role_llm_runner::ops::SESSION_SEND,
            &request,
            check,
            purpose,
        ))
        .await?;
        if reply.state == cortexkit_role_llm_runner::send::states::NOT_DELIVERED {
            self.child_scopes
                .finish_link(
                    &child.session,
                    reply.reason.as_deref() == Some("billing_owner_changed"),
                )
                .await;
        }
        Ok(reply)
    }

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
        let scope = self
            .child_scopes
            .for_session(child, ChildUse::Preflight)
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
