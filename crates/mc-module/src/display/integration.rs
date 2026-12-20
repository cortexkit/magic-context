use super::*;

#[cfg(test)]
#[path = "integration_tests.rs"]
mod tests;

use std::sync::LazyLock;

use cortexkit_role_tool_provider::ops::TOOL_VIEWS;
use subc_protocol::peer::{CallerAttestation, CallerClaim};

use crate::{
    display::{manifests, CallIdentity},
    module::tool_calls::{Completed, Pending},
    tool_views::read::{Read, ReadError},
};

/// Bind facts for this surface only. A matching live engine lease is still
/// required, because the handler's route table is keyed by channel alone.
#[derive(Clone)]
pub(super) struct ProviderBind {
    handle: RouteHandle,
    caller: Option<Arc<CallerAttestation>>,
    unscoped: bool,
}

impl ProviderBind {
    pub(super) fn new(request: &RouteBindRequest, role: RouteRole, lab: bool) -> Option<Self> {
        if !matches!(request.target, RouteTarget::ToolProvider { .. }) {
            return None;
        }
        let caller = request.peer.caller.as_ref().filter(|caller| {
            request.call_mode == CallMode::Classic
                && role == RouteRole::Tools
                && !lab
                && caller.claim == CallerClaim::Own
        });
        Some(Self {
            handle: request.handle,
            caller: caller.cloned().map(Arc::new),
            unscoped: request.scope.is_none(),
        })
    }

    pub(super) fn eligible(&self) -> bool {
        self.caller.is_some()
    }
}

pub(super) fn named_read(op: &str) -> Option<Read> {
    static READS: LazyLock<[(String, Read); 2]> =
        LazyLock::new(|| [Read::Memories, Read::Notes].map(|read| (read.declaration().op, read)));
    READS
        .iter()
        .find_map(|(name, read)| (name == op).then_some(*read))
}

fn error_refusal(error: subc_protocol::ErrorBody) -> Refusal {
    Refusal::new(&error.code, error.message, error.detail)
}

pub(super) fn read_denied() -> Refusal {
    error_refusal(ReadError::Denied.into())
}

pub(super) fn views_answer(arguments: &Value) -> Result<Vec<u8>, Refusal> {
    manifests::answer(arguments).map_err(error_refusal)
}

impl Handler {
    pub(super) async fn provider_read(
        &self,
        bound: &Bound,
        request: Option<&RequestCtx>,
        call: &ToolCallRequest,
    ) -> Option<Result<Vec<u8>, Refusal>> {
        let bind = bound.provider.as_ref()?;
        let read = named_read(&call.name)?;
        Some(
            self.read_view(bind, &bound.route, request, read, call.arguments.clone())
                .await,
        )
    }

    async fn read_view(
        &self,
        bind: &ProviderBind,
        route: &Route,
        request: Option<&RequestCtx>,
        read: Read,
        arguments: Value,
    ) -> Result<Vec<u8>, Refusal> {
        let request = request
            .filter(|ctx| ctx.route_handle() == bind.handle && bind.unscoped)
            .ok_or_else(read_denied)?;
        let caller = bind.caller.as_deref().ok_or_else(read_denied)?;
        let engine = self.display.get().ok_or_else(read_denied)?;
        let lease = engine.route(bind.handle).ok_or_else(read_denied)?;
        let principal = Principal::Reserved {
            module_id: route.session.runner.clone(),
        };
        let token = request.cancellation_token();
        let authorized = |provider: &crate::display::Observation| {
            lease.is_live()
                && !token.is_cancelled()
                && provider.authorizes(Some(&principal), Some(caller))
        };
        let before = engine
            .display_provider()
            .await
            .filter(&authorized)
            .ok_or_else(read_denied)?;
        self.module
            .read_authorized_view(read, arguments, async {
                let after = engine
                    .display_provider()
                    .await
                    .filter(&authorized)
                    .filter(|after| before.same_generation(after))
                    .ok_or(ReadError::Denied)?;
                Ok(move || authorized(&after) && before.same_generation(&after))
            })
            .await
            .map_err(|error| error_refusal(error.into()))
    }

    fn pending_display(
        &self,
        route: &Route,
        bind: &ProviderBind,
        request: &RequestCtx,
        call: &ToolCallRequest,
        fork: bool,
    ) -> Option<Pending> {
        if !bind.eligible()
            || request.route_handle() != bind.handle
            || fork
            || call.origin.is_some()
            || route.session.session.is_empty()
        {
            return None;
        }
        let key = call.call_key.as_deref()?;
        let pin = call.schema_pin.as_deref()?;
        let tool = manifests::served(pin)?;
        let identity = CallIdentity::new(
            Principal::Reserved {
                module_id: route.session.runner.clone(),
            },
            key,
            pin,
        )?;
        let engine = self.display.get()?;
        let handle = bind.handle;
        let lease = engine.route(handle)?;
        let engine = Arc::downgrade(engine);
        let token = request.cancellation_token();
        Some(Box::new(move || {
            let engine = engine.upgrade()?;
            if !lease.is_live() || token.is_cancelled() {
                return None;
            }
            engine.begin(handle, identity, tool, move || {
                token.is_cancelled() || !lease.is_live()
            })
        }))
    }

    /// Discovery ops use the role's `{name, arguments}` envelope.
    pub(super) async fn role_op(
        &self,
        route: &Route,
        call: &ToolCallRequest,
        _handle: Option<&subc_client_rs::ModuleHandle>,
    ) -> Option<Result<Vec<u8>, Refusal>> {
        let answer = match call.name.as_str() {
            TOOL_VIEWS => return Some(views_answer(&call.arguments)),
            cortexkit_role_tool_provider::ops::ROLE_DESCRIBE => {
                crate::catalog::role_describe_bytes()
            }
            cortexkit_role_tool_provider::ops::TOOL_CATALOG => {
                let root = route
                    .project
                    .as_ref()
                    .map(|project| project.root.as_str())
                    .or(route.workdir.as_deref());
                let project = route.project.as_ref().map(|project| project.id.as_str());
                #[cfg(feature = "managed-settings")]
                if let (Some(handle), Some(id), Some(loader)) =
                    (_handle, project, self.module.config().loader())
                {
                    loader.await_catalog_project_config(handle, id).await;
                }
                self.module
                    .catalog_for_project(root, project, &call.arguments)
            }
            _ => return None,
        };
        Some(answer.map_err(crate::catalog::CatalogError::into_refusal))
    }

    pub(super) async fn discovery_call(
        &self,
        route: &Route,
        call: &ToolCallRequest,
        handle: Option<&subc_client_rs::ModuleHandle>,
    ) -> Result<Vec<u8>, Refusal> {
        if call.name == cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION {
            return self.stop_session(None, call).await;
        }
        self.role_op(route, call, handle).await.unwrap_or_else(|| {
            Err(Refusal::new(
                codes::UNKNOWN_ROUTE_ROLE,
                format!("`{}` needs a route opened for tool-provider/v1", call.name),
                None,
            ))
        })
    }

    pub(super) async fn stop_session(
        &self,
        route: Option<&Route>,
        call: &ToolCallRequest,
    ) -> Result<Vec<u8>, Refusal> {
        use cortexkit_role_tool_provider::stop_session::{check_request, SessionKey};

        let key = route
            .filter(|route| {
                route.session.harness != MODULE_LEVEL_HARNESS && !route.session.session.is_empty()
            })
            .map(|route| {
                SessionKey::new(
                    &route.session.runner,
                    &route.session.harness,
                    &route.session.session,
                )
            });
        let args = check_request(call, key.as_ref())
            .map_err(|error| Refusal::new(&error.code, error.message, error.detail))?;
        let reply = self
            .module
            .stop_session(key.expect("validated session bind"), args.request_id)
            .await;
        Ok(serde_json::to_vec(reply.as_ref()).expect("stop replies serialize"))
    }

    /// Direct dispatch for tests without a live daemon route.
    #[cfg(test)]
    pub(super) async fn tool(&self, route: &Route, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        self.provider_tool(route, tool_call(body)?, body, Instant::now(), None, None)
            .await
    }

    /// An op on a `tool-provider/v1` route: a role op by name, or a model's
    /// call to one of the `ctx_*` tools about the session the route is bound
    /// to, answered with its tool result. `arrived` is when the transport
    /// received the call.
    pub(super) async fn provider_tool(
        &self,
        route: &Route,
        call: ToolCallRequest,
        body: &[u8],
        arrived: Instant,
        handle: Option<&subc_client_rs::ModuleHandle>,
        direct: Option<(&ProviderBind, &RequestCtx)>,
    ) -> Result<Vec<u8>, Refusal> {
        if call.name == cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION {
            return self.stop_session(Some(route), &call).await;
        }
        if let Some(answer) = self.role_op(route, &call, handle).await {
            return answer;
        }
        let (reply, display) = self
            .session_tool(route, call, body, arrived, direct)
            .await?;
        if let Some(display) = display {
            display.finish();
        }
        Ok(reply)
    }

    pub(super) async fn session_tool(
        &self,
        route: &Route,
        call: ToolCallRequest,
        body: &[u8],
        arrived: Instant,
        direct: Option<(&ProviderBind, &RequestCtx)>,
    ) -> Result<(Vec<u8>, Option<Completed>), Refusal> {
        // Model tools act on the session the route is bound to. Discovery
        // and authorized display reads have already been dispatched.
        if route.session.harness == MODULE_LEVEL_HARNESS {
            return Err(Refusal::new(
                codes::ROUTE_UNBOUND,
                format!("`{}` needs a route bound to the session", call.name),
                None,
            ));
        }
        if !call.name.starts_with("ctx_") {
            let error = cortexkit_role_tool_provider::errors::unknown_tool(&call.name);
            return Err(Refusal::new(&error.code, error.message, None));
        }
        // A malformed call key or pin, or a pin naming another tool, is
        // refused before anything runs; a pin ck-mc can no longer honour is
        // refused by name, and the runner records it as the call's result.
        let pin = cortexkit_role_tool_provider::call::check_call(&call)
            .map_err(|error| Refusal::new(&error.code, error.message, error.detail))?;
        if let Some(pin) = pin {
            if let Err(refused) = crate::catalog::check_pin(&pin) {
                return Err(Refusal::new(
                    refused.code,
                    format!("{} can no longer honour this call's schema pin", pin.tool),
                    Some(refused.detail),
                ));
            }
        }
        // A quick question forked from a chat carries the role's `fork_id`.
        // Only a read-only tool can run there, without changing the original
        // chat or any other session. A malformed marker is refused before
        // anything runs. No ck-mc tool requires user approval on this route.
        let fork = fork_call(body, &call.name)?;
        let pending = direct
            .and_then(|(bind, request)| self.pending_display(route, bind, request, &call, fork));
        let (answer, display) = self
            .module
            .tool_at_observed(route, &call.name, call.arguments, fork, arrived, pending)
            .await
            .map_err(refusal)?;
        let (text, is_error) = match answer {
            Ok(output) => (output, false),
            Err(ModuleError::Tool(output)) => (output, true),
            Err(other) => return Err(refusal(other)),
        };
        let mut result =
            ToolResult::new(vec![ContentPart::text(crate::tool_output::bounded(text))]);
        if is_error {
            result.is_error = Some(true);
        }
        let reply = serde_json::to_vec(&result).expect("answers serialize");
        Ok((reply, display))
    }
}
