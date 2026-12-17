//! Binds codemode routes and serves their requests through the live head chat.

use super::*;
use subc_protocol::scope::ParentState;

impl Handler {
    pub(super) fn bind_program(&self, request: &RouteBindRequest) -> BindDecision {
        // Basal carries runs and Prefrontal owns their scopes (Subconscious docs/scopes.md §4a–§4b).
        const PROGRAM_CARRIER: &str = "basal";
        const RUN_SCOPE_OWNER: &str = "prefrontal";
        // Automations opens program routes by their tool-provider target and
        // doesn't declare a role. Reject incompatible roles if supplied, but
        // don't use the declaration to limit what an admitted program can call.
        if !matches!(&request.target, RouteTarget::ToolProvider { module_id } if module_id == crate::MODULE_ID)
            || !matches!(&request.principal, Some(Principal::Reserved { module_id }) if module_id == PROGRAM_CARRIER)
            || !matches!(
                RouteRole::declared(request.role_versions.as_ref()),
                Some(RouteRole::Tools | RouteRole::Discovery)
            )
        {
            return BindDecision::reject(
                "codemode_route_not_admitted",
                "Only the attested program carrier may open a codemode tool route.",
            );
        };
        let Some(stamp) = request.scope.as_ref().filter(|scope| {
            scope.kind == ScopeKind::Ephemeral
                && matches!(&scope.owner, Principal::Reserved { module_id } if module_id == RUN_SCOPE_OWNER)
                && scope.attributes.run_id.as_ref().is_some_and(|id| !id.is_empty())
        }) else {
            return BindDecision::reject(
                "codemode_route_not_admitted",
                "A codemode tool route needs a daemon-stamped program scope.",
            );
        };
        self.program_routes.lock().expect("program routes").insert(
            request.handle.channel,
            ProgramBinding {
                handle: request.handle,
                kind: ProgramRoute::Run {
                    scope: Arc::new(stamp.clone()),
                },
            },
        );
        BindDecision::accept()
    }

    pub(super) async fn dispatch_program(
        &self,
        channel: u16,
        body: &[u8],
        arrived: Instant,
        handle: Option<&subc_client_rs::ModuleHandle>,
        request_route: Option<RouteHandle>,
    ) -> Option<Result<Vec<u8>, Refusal>> {
        let (bound_handle, stamp) = self
            .program_routes
            .lock()
            .expect("program routes")
            .get(&channel)
            .and_then(|binding| match &binding.kind {
                ProgramRoute::Run { scope } => Some((binding.handle, Arc::clone(scope))),
                ProgramRoute::Head { .. } => None,
            })?;
        if request_route.is_some_and(|handle| handle != bound_handle) {
            return Some(Err(codemode_chat_unavailable("route_changed")));
        }
        Some(self.codemode_tool(&stamp, body, arrived, handle).await)
    }

    async fn codemode_tool(
        &self,
        stamp: &ScopeStamp,
        body: &[u8],
        arrived: Instant,
        handle: Option<&subc_client_rs::ModuleHandle>,
    ) -> Result<Vec<u8>, Refusal> {
        use cortexkit_role_tool_provider::ops::{ROLE_DESCRIBE, TOOL_CATALOG};

        let call = tool_call(body);
        tracing::info!(
            target: "mc_module::transport",
            tool = call.as_ref().map_or("(invalid request)", |call| &call.name),
            agent_id = stamp.attributes.agent_id.as_deref().unwrap_or(""),
            run_id = stamp.attributes.run_id.as_deref().unwrap_or(""),
            call_mode = "codemode",
            "ck-mc: codemode tool call"
        );
        let call = call?;
        // Discovery ops describe the provider; they are not model tools and
        // don't require a per-tool mode or a declared role on the route.
        let discovery_op = matches!(call.name.as_str(), ROLE_DESCRIBE | TOOL_CATALOG);
        if !discovery_op && !crate::catalog::serves_codemode(&call.name) {
            return Err(Refusal::new(
                "call_mode_unsupported",
                "This tool is not available in codemode.",
                Some(json!({"tool": call.name, "mode": "codemode"})),
            ));
        }
        let route = self.resolve_program_chat(stamp).inspect_err(|refusal| {
            // The caller sees only the code; the reason and the stamp facts
            // it rests on are what an operator needs to find the gap.
            let reason = refusal
                .detail
                .as_ref()
                .and_then(|detail| detail.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("");
            tracing::warn!(
                target: "mc_module::transport",
                reason,
                tool = call.name.as_str(),
                run_id = stamp.attributes.run_id.as_deref().unwrap_or(""),
                agent_id = stamp.attributes.agent_id.as_deref().unwrap_or(""),
                parent_state = ?stamp.parent_state,
                parent = ?stamp.parent,
                owner_authorized = stamp.owner_authorized,
                delegates = stamp.attributes.delegates,
                head_scopes = ?self.live_head_scopes(),
                "ck-mc: codemode call has no usable head chat"
            );
        })?;
        if discovery_op {
            return self.discovery_call(&route, &call, handle).await;
        }
        // The program host (Prefrontal) links runs to the head chat without
        // granting agent authority. A link lets programs read the head agent's
        // memories and notes; changing them requires both delegation facts.
        if !(stamp.owner_authorized && stamp.attributes.delegates) {
            require_program_read(&call)?;
        }
        self.session_tool(&route, call, body, arrived).await
    }

    fn resolve_program_chat(&self, stamp: &ScopeStamp) -> Result<Route, Refusal> {
        let parent = match stamp.parent_state {
            Some(ParentState::Linked) => stamp.parent.as_ref(),
            Some(ParentState::Pending) => return Err(codemode_chat_unavailable("parent_pending")),
            Some(ParentState::Ended) => return Err(codemode_chat_unavailable("parent_ended")),
            _ => None,
        }
        .ok_or_else(|| codemode_chat_unavailable("parent_unlinked"))?;
        let bindings = self.program_routes.lock().expect("program routes");
        // The link only names a scope. The live head route, at exactly the
        // stamped epoch, supplies all of the chat's access context.
        let mut heads = bindings.values().filter_map(|binding| match &binding.kind {
            ProgramRoute::Head {
                scope,
                route,
                live: true,
            } if scope == parent => Some(route.as_ref()),
            _ => None,
        });
        let head = heads
            .next()
            .ok_or_else(|| codemode_chat_unavailable("no_head_route"))?;
        if heads.any(|route| route != head) {
            return Err(codemode_chat_unavailable("ambiguous_head"));
        }
        let agent = stamp
            .attributes
            .agent_id
            .as_deref()
            .filter(|id| !id.is_empty());
        if agent.is_none() || head.agent_id.as_deref() != agent {
            return Err(codemode_chat_unavailable("agent_mismatch"));
        }
        Ok(head.clone())
    }

    /// The head scopes a program can be linked to right now, for the refusal log.
    fn live_head_scopes(&self) -> Vec<String> {
        self.program_routes
            .lock()
            .expect("program routes")
            .values()
            .filter_map(|binding| match &binding.kind {
                ProgramRoute::Head {
                    scope, live: true, ..
                } => Some(format!("{scope:?}")),
                _ => None,
            })
            .collect()
    }
}

fn require_program_read(call: &ToolCallRequest) -> Result<(), Refusal> {
    let (action, read_action) = match call.name.as_str() {
        "ctx_expand" | "ctx_search" => return Ok(()),
        "ctx_memory" => (crate::memory_tool::action(&call.arguments), Some("get")),
        "ctx_note" => (crate::notes::action(&call.arguments), Some("read")),
        _ => ("", None),
    };
    if Some(action) == read_action {
        return Ok(());
    }
    Err(Refusal::new(
        "codemode_read_only",
        "Programs can only read Magic Context. Call this tool directly to change memories or notes.",
        Some(json!({"tool": call.name, "action": action})),
    ))
}

fn codemode_chat_unavailable(reason: &'static str) -> Refusal {
    Refusal::new(
        "codemode_chat_unavailable",
        "The program cannot use the head chat's Magic Context tools.",
        Some(json!({"reason": reason})),
    )
}
