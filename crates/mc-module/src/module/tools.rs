//! The `tool.catalog` answers and `ctx_*` tool calls on a chat's route.

use super::*;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// The `tool.catalog` answer for a plan item, as RFC 8785 canonical
    /// JSON: the tools a preset gets and their guidance text, from the
    /// project's configuration when the route's scope names a project, else
    /// the user's alone. It depends on no session, so it never waits on one.
    pub fn catalog(
        &self,
        project_root: Option<&str>,
        arguments: &Value,
    ) -> Result<Vec<u8>, crate::catalog::CatalogError> {
        self.catalog_for_project(project_root, None, arguments)
    }

    pub(crate) fn catalog_for_project(
        &self,
        project_root: Option<&str>,
        project_id: Option<&str>,
        arguments: &Value,
    ) -> Result<Vec<u8>, crate::catalog::CatalogError> {
        let config = self.catalog_config_for_project(project_root, project_id);
        let management = self.configured_management(project_root, project_id);
        crate::catalog::catalog_answer_for_management(arguments, &config, management)
    }

    pub(crate) async fn catalog_for_route(
        &self,
        route: &Route,
        project_root: Option<&str>,
        project_id: Option<&str>,
        arguments: &Value,
    ) -> Result<Vec<u8>, crate::catalog::CatalogError> {
        if route.personal() {
            let mut config = self.personal_catalog_config(route, project_root);
            if !route.personal_worker() {
                if self.hold_personal_project(route).is_err() {
                    config.local_project_memory = true;
                } else if let Some((db, project)) =
                    self.inner.db.as_ref().zip(route.project.as_ref())
                {
                    self.inner
                        .project_checks
                        .refresh_for_catalog(db, self.inner.client.as_ref(), &project.id)
                        .await;
                    config.local_project_memory = self.local_project_memory(route);
                }
            }
            let mut worker_arguments;
            let arguments =
                if route.personal_worker() && (arguments.is_object() || arguments.is_null()) {
                    worker_arguments = arguments.clone();
                    worker_arguments["preset"] =
                        serde_json::json!(crate::catalog::Preset::Worker.as_str());
                    &worker_arguments
                } else {
                    arguments
                };
            let management = crate::management::personal(&self.inner.config, project_root);
            let answer =
                crate::catalog::catalog_answer_for_management(arguments, &config, management)?;
            self.log_personal_catalog(route, management, &answer);
            return Ok(answer);
        }
        let config = self.catalog_config_for_project(project_root, project_id);
        let management = self
            .inner
            .set_up
            .lock()
            .expect("setup sessions")
            .get(&route.session)
            .map(|setup| setup.management)
            .unwrap_or_else(|| self.configured_management(project_root, project_id));
        crate::catalog::catalog_answer_for_management(arguments, &config, management)
    }

    /// The app registers these tools itself and can keep an older list, so
    /// the log says what this module last answered. An app asks again and
    /// again; only a changed answer gets a line, and the first after a Setup.
    fn log_personal_catalog(
        &self,
        route: &Route,
        management: crate::management::Management,
        answer: &[u8],
    ) {
        let Ok(answer) = serde_json::from_slice::<Value>(answer) else {
            return;
        };
        let held = (
            answer["tools"].as_array().map_or(0, Vec::len),
            answer["system_text"]["text"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
        );
        let mut set_up = self.inner.set_up.lock().expect("setup sessions");
        if let Some(setup) = set_up.get_mut(&route.session) {
            if setup.catalog.replace(held) == Some(held) {
                return;
            }
        }
        drop(set_up);
        tracing::info!(
            session = %route.session.session,
            tool_count = %held.0,
            instructions = %held.1,
            ?management,
            "ck-mc: tool.catalog: answered for a person's own chat"
        );
    }

    pub(crate) fn personal_catalog_config(
        &self,
        route: &Route,
        root: Option<&str>,
    ) -> crate::catalog::CatalogConfig {
        let mut config = self.inner.config.personal_catalog(root);
        config.local_project_memory = self.local_project_memory(route);
        config
    }

    fn local_project_memory(&self, route: &Route) -> bool {
        let Some((db, project)) = self.inner.db.as_ref().zip(route.project.as_ref()) else {
            return true;
        };
        db.with_connection(|conn| crate::personal::projects::held(conn, &project.id))
            .unwrap_or(true)
    }

    fn configured_management(
        &self,
        root: Option<&str>,
        project_id: Option<&str>,
    ) -> crate::management::Management {
        let settings = self
            .inner
            .config
            .resolve_for_project(root, project_id, "", 0);
        crate::management::manages(&settings, project_id)
    }

    pub(crate) fn catalog_config_for_project(
        &self,
        project_root: Option<&str>,
        project_id: Option<&str>,
    ) -> crate::catalog::CatalogConfig {
        self.inner
            .config
            .catalog_for_project(project_root, project_id)
    }

    /// The preset and compacting state a tool call on the chat's own route is
    /// served with, read without starting or waking the chat's worker. A
    /// Setup in this process names the preset, and a set-up chat compacts.
    /// Otherwise the saved row decides, as it does when a tool call restores
    /// the chat before its next Setup: a saved chat compacts with its saved
    /// preset (`head` when the row names none), and a chat with no row only
    /// uses tools, under the `head` preset a tools-only session gets. A chat
    /// whose row can't be read counts as saved: its tools stay listed, and a
    /// call that needs the state is refused until it can be read.
    pub(crate) fn chat_tool_selection(
        &self,
        session: &SessionRef,
    ) -> (crate::catalog::Preset, bool) {
        if let Some(held) = self
            .inner
            .set_up
            .lock()
            .expect("setup sessions")
            .get(session)
        {
            return (held.preset, held.management.managed());
        }
        let saved = match &self.inner.store {
            Some(store) => store.peek_state(session),
            None => Ok(None),
        };
        match saved {
            Err(_) => (crate::catalog::Preset::Head, true),
            Ok(Some(durable)) => (
                durable
                    .preset
                    .as_deref()
                    .and_then(crate::catalog::Preset::parse)
                    .unwrap_or(crate::catalog::Preset::Head),
                durable.management.managed(),
            ),
            Ok(None) => (crate::catalog::Preset::Head, false),
        }
    }

    pub(crate) fn chat_tool_selection_on_route(
        &self,
        route: &Route,
    ) -> (crate::catalog::Preset, bool) {
        let (preset, compacting) = self.chat_tool_selection(&route.session);
        if route.personal() {
            (
                if route.personal_worker() {
                    crate::catalog::Preset::Worker
                } else {
                    preset
                },
                crate::management::personal(
                    &self.inner.config,
                    crate::route::memory_folder(route.project.as_ref(), route.workdir.as_deref()),
                )
                .managed(),
            )
        } else {
            (preset, compacting)
        }
    }

    /// A `ctx_*` tool call from a session's model, on the session's tool
    /// route. A session that never had a Setup is one Magic Context only
    /// serves tools to ([`Session::tools_only`]); its first call starts its
    /// worker.
    pub async fn tool(
        &self,
        route: &Route,
        name: &str,
        input: Value,
    ) -> Result<String, ModuleError> {
        self.tool_at(route, name, input, false, std::time::Instant::now())
            .await
    }

    /// [`Module::tool`] for a call the transport received at `arrived`. A
    /// `ctx_search` or `ctx_memory` call that took
    /// [`crate::tool_timing::SLOW`] or longer from then is logged with the
    /// time each of its steps took, the wait for the session's worker
    /// included ([`crate::tool_timing`]). `fork` marks a call carrying the
    /// tool-provider role's `fork_id`, which the transport admits only for
    /// the tools the catalog marks read-only.
    pub async fn tool_at(
        &self,
        route: &Route,
        name: &str,
        input: Value,
        fork: bool,
        arrived: std::time::Instant,
    ) -> Result<String, ModuleError> {
        self.admit(&route.session)?;
        if route.personal() && name == "ctx_memory" && crate::memory_tool::writes(&input) {
            self.hold_personal_project(route)?;
        }
        // Tests stop an admitted call here, before the worker-map lock, to
        // force a move's hold in between.
        #[cfg(test)]
        {
            let hook = {
                let mut hook = AFTER_TOOL_ADMIT.lock().unwrap();
                if hook.as_ref().is_some_and(|(key, ..)| key == &route.session) {
                    hook.take()
                } else {
                    None
                }
            };
            if let Some((_, reached, release)) = hook {
                let _ = reached.send(());
                let _ = release.await;
            }
        }
        let (reply, answer) = oneshot::channel();
        if name == "ctx_memory" {
            project_packs::remember_folder(&self.inner, route, false);
        }
        {
            let key = &route.session;
            let mut workers = self.inner.workers.lock().expect("worker map");
            let slot = self
                .worker_slot(&mut workers, key)
                .map_err(ModuleError::Gated)?;
            let worker = self.running(slot, key).map_err(ModuleError::Gated)?;
            let mut timing = Box::new(crate::tool_timing::ToolTiming::new(arrived));
            timing.mark("route");
            worker
                .send(Job::Tool {
                    route: route.clone(),
                    name: name.to_owned(),
                    input,
                    fork,
                    reply,
                    timing,
                })
                .map_err(|_| ModuleError::Stopped)?;
        }
        answer.await.map_err(|_| ModuleError::Stopped)?
    }
}
