//! Binds codemode routes and serves their requests through the live head chat.

use super::*;
use subc_protocol::scope::ParentState;

const RESIDENCE_DEADLINE: Duration = Duration::from_secs(2);
const RESIDENCE_CACHE_TTL: Duration = Duration::from_secs(30);
const RESIDENCE_CACHE_CAPACITY: usize = 32;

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
        use cortexkit_role_tool_provider::ops::{ROLE_DESCRIBE, TOOL_CATALOG, TOOL_VIEWS};

        let call = tool_call(body);
        tracing::info!(
            target: "mc_module::transport",
            tool = call.as_ref().map_or("(invalid request)", |call| &call.name),
            agent_id = stamp.attributes.agent_id.as_deref().unwrap_or(""),
            run_id = stamp.attributes.run_id.as_deref().unwrap_or(""),
            call_mode = "codemode",
            "ck-mc: codemode tool call"
        );
        let mut call = call?;
        // Discovery ops describe the provider; they are not model tools and
        // don't require a per-tool mode or a declared role on the route.
        let discovery_op = matches!(
            call.name.as_str(),
            ROLE_DESCRIBE | TOOL_CATALOG | TOOL_VIEWS
        );
        if tool_views_route::named_read(&call.name).is_some() {
            return Err(tool_views_route::read_denied());
        }
        if !discovery_op && !crate::catalog::serves_codemode(&call.name) {
            return Err(Refusal::new(
                "call_mode_unsupported",
                "This tool is not available in codemode.",
                Some(json!({"tool": call.name, "mode": "codemode"})),
            ));
        }
        let route = self
            .resolve_program_chat(stamp)
            .await
            .inspect_err(|refusal| {
                // The caller sees only the code; the reason and the stamp facts
                // it rests on are what an operator needs to find the gap.
                let reason = refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let ambiguous_routes = (reason == "ambiguous_head")
                    .then(|| self.live_head_routes(stamp.parent.as_ref()));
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
                    head_routes = ?ambiguous_routes,
                    "ck-mc: codemode call has no usable head chat"
                );
            })
            .map_err(|refusal| explain_refused_write(refusal, &call))?;
        if discovery_op {
            if call.name == TOOL_CATALOG {
                self.fill_chat_catalog_request(&route, &mut call.arguments);
            }
            return self.discovery_call(&route, &call, handle).await;
        }
        // A program call runs as a direct call from the chat that started the
        // program: the same route, so the same session, project and agent, and
        // the same checks (the chat's preset and plan, memory levels,
        // ownership and visibility). It can read and change exactly what that
        // chat's own direct call could, and nothing more.
        self.session_tool(&route, call, body, arrived, None)
            .await
            .map(|(reply, _)| reply)
    }

    /// Automations asks for a program's catalog on the run's own route with
    /// the shared request type's defaults (`{"params": {}}`), and possibly again
    /// with only `{"preset": <run preset>}`. Without
    /// `params` the catalog would describe a non-compacting chat and leave out
    /// tools such as `ctx_expand` that the head chat really has, so the program
    /// would see a tool in its list and then be refused when it calls it. A
    /// request that names no preset, or the chat's own preset, and carries no
    /// `params` is therefore answered for the head chat's own preset and
    /// compacting state, the selection its classic tool route serves calls
    /// with. Explicit `params`, a `composition` (which decides compacting
    /// itself) or another named preset are answered as asked.
    fn fill_chat_catalog_request(&self, route: &Route, arguments: &mut Value) {
        // A request with no arguments at all is the same as `{}`.
        if arguments.is_null() {
            *arguments = json!({});
        }
        let Some(arguments) = arguments.as_object_mut() else {
            return;
        };
        // The shared request type always writes `params`, as `{}` when the
        // caller has none, so an empty object means "no params" here.
        let params_given = arguments
            .get("params")
            .is_some_and(|params| params.as_object().is_none_or(|params| !params.is_empty()));
        if params_given || arguments.contains_key("composition") {
            return;
        }
        let (preset, compacting) = self.module.chat_tool_selection(&route.session);
        match arguments.get("preset") {
            None => {
                arguments.insert("preset".into(), json!(preset.as_str()));
            }
            Some(named)
                if named.as_str().and_then(crate::catalog::Preset::parse) == Some(preset) => {}
            Some(_) => return,
        }
        arguments.insert("params".into(), json!({"compacting": compacting}));
        tracing::info!(
            target: "mc_module::transport",
            session = %route.session.session,
            preset = preset.as_str(),
            compacting,
            "ck-mc: codemode catalog answered for the head chat's own tools"
        );
    }

    async fn resolve_program_chat(&self, stamp: &ScopeStamp) -> Result<Route, Refusal> {
        let parent = match stamp.parent_state {
            Some(ParentState::Linked) => stamp.parent.as_ref(),
            Some(ParentState::Pending) => return Err(codemode_chat_unavailable("parent_pending")),
            Some(ParentState::Ended) => return Err(codemode_chat_unavailable("parent_ended")),
            _ => None,
        }
        .ok_or_else(|| codemode_chat_unavailable("parent_unlinked"))?;
        let mut heads = Vec::new();
        {
            let bindings = self.program_routes.lock().expect("program routes");
            // The link only names a scope. The live head route, at exactly the
            // stamped epoch, supplies all of the chat's access context.
            for route in bindings.values().filter_map(|binding| match &binding.kind {
                ProgramRoute::Head {
                    scope,
                    route,
                    live: true,
                } if scope == parent => Some(route.as_ref()),
                _ => None,
            }) {
                if !heads.contains(route) {
                    heads.push(route.clone());
                }
            }
        }
        let agent = stamp
            .attributes
            .agent_id
            .as_deref()
            .filter(|id| !id.is_empty());
        if let [head] = heads.as_slice() {
            return check_program_agent(head, agent).map(|()| head.clone());
        }
        let agent = agent.ok_or_else(|| codemode_chat_unavailable("agent_mismatch"))?;
        // Classic tool routes close when ck-mc restarts and reopen only on the
        // chat's next direct Magic Context call. Entorhinal's residence record
        // survives that gap, and also follows harness switches and moves, so it
        // is the authority when the live route set is absent or ambiguous.
        let residence = self.residence_route(agent).await?;
        if heads.is_empty() {
            return Ok(residence);
        }
        // With several live routes, residence only identifies the current chat;
        // the attested route still supplies its project, workdir and agent.
        let head = heads
            .into_iter()
            .find(|route| route.session == residence.session)
            .ok_or_else(|| codemode_chat_unavailable("ambiguous_head"))?;
        check_program_agent(&head, Some(agent)).map(|()| head)
    }

    async fn residence_route(&self, agent: &str) -> Result<Route, Refusal> {
        if let Some(route) = self
            .residence_cache
            .lock()
            .expect("codemode residence cache")
            .get(agent)
            .filter(|(read_at, _)| read_at.elapsed() < RESIDENCE_CACHE_TTL)
            .map(|(_, route)| route.clone())
        {
            return Ok(route);
        }
        // One bounded read performs no retries. Pages, when present, advance by
        // their cursors under this same deadline rather than starting new waits.
        let route = tokio::time::timeout(RESIDENCE_DEADLINE, self.read_residence_route(agent))
            .await
            .map_err(|_| codemode_chat_unavailable("residence_unavailable"))?
            .map_err(codemode_chat_unavailable)?;
        let mut cache = self
            .residence_cache
            .lock()
            .expect("codemode residence cache");
        cache.retain(|_, (read_at, _)| read_at.elapsed() < RESIDENCE_CACHE_TTL);
        if cache.len() >= RESIDENCE_CACHE_CAPACITY && !cache.contains_key(agent) {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (read_at, _))| *read_at)
                .map(|(agent, _)| agent.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(agent.to_owned(), (Instant::now(), route.clone()));
        Ok(route)
    }

    async fn read_residence_route(&self, agent: &str) -> Result<Route, &'static str> {
        use cortexkit_agent_identity::{AgentSessionsParams, Request};

        let identity = crate::agent_data::resolve::lookup_identity();
        let client = self.module.runner_client();
        let mut cursor = None;
        let mut cursors = HashSet::new();
        let mut sessions = Vec::new();
        loop {
            if !cursors.insert(cursor.clone()) {
                return Err("residence_unavailable");
            }
            let body = serde_json::to_vec(&Request::new(
                "agent.sessions",
                AgentSessionsParams::new(agent.to_owned(), cursor, None, Some(true)),
            ))
            .expect("agent sessions request is JSON");
            let Some(Ok(bytes)) = client.entorhinal_call(&identity, body).await else {
                return Err("residence_unavailable");
            };
            let page = decode_agent_sessions(&bytes).ok_or("residence_unavailable")?;
            sessions.extend(page.sessions);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let head = select_head(sessions).ok_or("no_head_residence")?;
        let runner = head
            .runner
            .filter(|runner| !runner.is_empty())
            .ok_or("no_runner")?;
        let (Some(harness), Some(session)) = (head.harness, head.session) else {
            return Err("residence_unavailable");
        };
        let workdir = head.project_root;
        let project = if let Some(root) = workdir.as_deref() {
            match crate::memory_context::read_project(client, &identity, root).await {
                crate::memory_context::ContextAnswer::Answer(reply) => {
                    reply.project_id.map(|id| Project {
                        id,
                        root: root.to_owned(),
                    })
                }
                crate::memory_context::ContextAnswer::Refused { .. }
                | crate::memory_context::ContextAnswer::NotAnswering => {
                    return Err("residence_unavailable");
                }
            }
        } else {
            None
        };
        Ok(Route {
            session: SessionRef::new(runner, harness, session),
            project,
            workdir,
            agent_id: Some(agent.to_owned()),
        })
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
    /// The differing live routes for an ambiguous parent, for the refusal log.
    fn live_head_routes(&self, parent: Option<&ScopeParent>) -> Vec<Route> {
        self.program_routes
            .lock()
            .expect("program routes")
            .values()
            .filter_map(|binding| match &binding.kind {
                ProgramRoute::Head {
                    scope,
                    route,
                    live: true,
                } if Some(scope) == parent => Some(route.as_ref().clone()),
                _ => None,
            })
            .collect()
    }
}

fn check_program_agent(head: &Route, agent: Option<&str>) -> Result<(), Refusal> {
    if agent.is_none() || head.agent_id.as_deref() != agent {
        return Err(codemode_chat_unavailable("agent_mismatch"));
    }
    Ok(())
}

pub(super) fn decode_agent_sessions(
    bytes: &[u8],
) -> Option<cortexkit_agent_identity::AgentSessionsReply> {
    serde_json::from_slice::<cortexkit_agent_identity::Success<_>>(bytes)
        .ok()
        .map(|reply| reply.result)
}

pub(super) fn select_head(
    sessions: Vec<cortexkit_agent_identity::AgentSessionRecord>,
) -> Option<cortexkit_agent_identity::AgentSessionRecord> {
    use cortexkit_agent_identity::SessionLiveness;

    let heads = sessions
        .into_iter()
        .filter(|row| row.role.is_none() && row.ended_at_ms.is_none())
        .collect::<Vec<_>>();
    if let Some(active) = heads
        .iter()
        .filter(|row| matches!(row.liveness, SessionLiveness::Active))
        .max_by_key(|row| row.registered_at_ms)
        .cloned()
    {
        return Some(active);
    }
    heads.into_iter().max_by_key(|row| row.registered_at_ms)
}

/// Whether a call can change memories or notes. Anything other than a known
/// read action counts as a change, so an unknown action is never treated as
/// a read.
fn changes_memories_or_notes(call: &ToolCallRequest) -> bool {
    match call.name.as_str() {
        "ctx_memory" => !matches!(crate::memory_tool::action(&call.arguments), "get" | "list"),
        "ctx_note" => crate::notes::action(&call.arguments) != "read",
        _ => false,
    }
}

/// A program is refused every call while the chat that started it is not
/// linked to it. A read keeps the general refusal; a write is told why it
/// cannot change anything and what to do instead. The code and the detail
/// stay the same, so callers that branch on them see no difference.
fn explain_refused_write(refusal: Refusal, call: &ToolCallRequest) -> Refusal {
    let reason = refusal
        .detail
        .as_ref()
        .and_then(|detail| detail.get("reason"))
        .and_then(Value::as_str);
    let message = match reason {
        Some("parent_ended") => {
            "The chat that started this program has ended, so the program cannot change memories or notes. Make the change from a chat that is still running."
        }
        Some("parent_pending") => {
            "The chat that started this program is not connected to it yet, so the program cannot change memories or notes. Try again in a moment, or call the tool directly from the chat."
        }
        Some("parent_unlinked") => {
            "This program was not started from a chat, so it cannot change memories or notes. Call the tool directly from a chat."
        }
        _ => return refusal,
    };
    if !changes_memories_or_notes(call) {
        return refusal;
    }
    Refusal::new(&refusal.code, message, refusal.detail)
}

fn codemode_chat_unavailable(reason: &'static str) -> Refusal {
    Refusal::new(
        "codemode_chat_unavailable",
        "The program cannot use the head chat's Magic Context tools.",
        Some(json!({"reason": reason})),
    )
}
