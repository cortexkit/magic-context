use super::*;

use std::time::Instant;

use crate::{
    display::{Call, FinalFacts},
    tool_facts::Collector,
};

pub(crate) struct ToolObservation<'a> {
    pub(crate) timing: &'a mut crate::tool_timing::ToolTiming,
    pub(crate) facts: Option<&'a mut Collector>,
    pub(crate) display: Option<&'a Call>,
}

pub(crate) type Pending = Box<dyn FnOnce() -> Option<Call> + Send>;
pub(crate) type Answer = (Result<String, ModuleError>, Option<Completed>);

pub(crate) struct Completed(Call, Option<FinalFacts>);

impl Completed {
    pub(crate) fn finish(self) {
        self.0.finish(self.1);
    }
}

pub(super) struct Tool {
    pub(super) route: Route,
    pub(super) name: String,
    pub(super) timing: Box<crate::tool_timing::ToolTiming>,
    input: Value,
    // A read-only fork never observes or publishes facts.
    fork: bool,
    pending: Option<Pending>,
    pub(super) reply: oneshot::Sender<Answer>,
}

impl Tool {
    #[cfg(test)]
    pub(super) fn with_pending_for_test(
        route: Route,
        name: &str,
        input: Value,
        reply: oneshot::Sender<Answer>,
        pending: Pending,
    ) -> Self {
        Self {
            route,
            name: name.into(),
            timing: Box::new(crate::tool_timing::ToolTiming::new(Instant::now())),
            input,
            fork: false,
            pending: Some(pending),
            reply,
        }
    }

    pub(super) async fn run<C: RunnerClient>(
        self,
        inner: &Arc<Inner<C>>,
        slot: &mut Option<Session>,
        own: &mpsc::WeakUnboundedSender<Job>,
        jobs_run: &crate::tool_timing::WorkerJobs,
        processing_started: Instant,
    ) {
        let Self {
            route,
            name,
            input,
            fork,
            pending,
            reply,
            mut timing,
        } = self;
        timing.mark("settings");
        if slot.is_none() {
            let mut fresh = Session::tools_only(&route, inner.db.clone());
            fresh.set_store(inner.store.clone());
            if let Some(durable) = inner
                .store
                .as_ref()
                .and_then(|store| store.load(&route.session))
            {
                // Summaries first: restoring checks the saved
                // state against them.
                fresh.load_summaries();
                fresh.restore(durable);
                fresh.restore_for_tools(inner.client.as_ref()).await;
                timing.mark("restore");
            }
            *slot = Some(fresh);
        }
        let session = slot.as_mut().expect("tool session");
        let (root, model, usable) = session.config_inputs();
        let project = session.config_project_id();
        let settings = inner
            .config
            .resolve_for_project(root, project, &model, usable);
        let config = inner.config.catalog_for_tool_call(root, project);
        timing.mark("config");
        let mut completed = None;
        let answer = if !session.serves_tool(&name, &config) {
            Err(ModuleError::UnknownTool(name.clone()))
        } else if name == "ctx_memory" && !settings.memory_enabled {
            Err(ModuleError::Tool(
                "Cross-session memory is disabled for this project.".into(),
            ))
        } else if let Err(error) = session.tool_gate(&name) {
            Err(ModuleError::Tool(error))
        } else {
            if name == "ctx_memory" {
                project_packs::ensure(inner, &route, session, None, own).await;
                timing.mark("memory_context");
            }
            let dreamer = (name == "ctx_memory"
                && matches!(input["action"].as_str(), Some("accept" | "keep")))
            .then(|| inner.config.keeper_tool_settings());
            let display = pending.filter(|_| !fork).and_then(|begin| begin());
            let mut observed = display.as_ref().map(|_| Collector::default());
            let answer = session
                .tool_timed_observed(
                    inner.client.as_ref(),
                    &settings,
                    &name,
                    &input,
                    crate::config::ToolOptions {
                        fork,
                        dreamer: dreamer.as_ref(),
                    },
                    ToolObservation {
                        timing: &mut timing,
                        facts: observed.as_mut(),
                        display: display.as_ref(),
                    },
                )
                .await
                .map_err(ModuleError::Tool);
            if let Some(call) = display {
                call.end();
                let elapsed = processing_ms(processing_started, Instant::now());
                let facts = observed.and_then(|facts| FinalFacts::from_collector(facts, elapsed));
                completed = Some(Completed(call, facts));
            }
            answer
        };
        let _ = reply.send((answer, completed));
        // After the answer has left, so writing the line
        // never delays it.
        if matches!(name.as_str(), "ctx_search" | "ctx_memory") {
            timing.log(&name, &route.session, &input, jobs_run);
        }
    }
}

fn processing_ms(started: Instant, finished: Instant) -> i64 {
    i64::try_from(finished.saturating_duration_since(started).as_millis()).unwrap_or(i64::MAX)
}

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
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
        self.tool_at_observed(route, name, input, fork, arrived, None)
            .await?
            .0
    }

    pub(crate) async fn tool_at_observed(
        &self,
        route: &Route,
        name: &str,
        input: Value,
        fork: bool,
        arrived: Instant,
        pending: Option<Pending>,
    ) -> Result<Answer, ModuleError> {
        self.admit(&route.session)?;
        // Tests set the session's transfer gate between initial admission and
        // queueing, to check that a call cannot enter a newly frozen session.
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
                .send(Job::Tool(Tool {
                    route: route.clone(),
                    name: name.to_owned(),
                    input,
                    fork,
                    pending,
                    reply,
                    timing,
                }))
                .map_err(|_| ModuleError::Stopped)?;
        }
        answer.await.map_err(|_| ModuleError::Stopped)
    }
}

impl Module<crate::transport::SubcRunnerClient> {
    pub(crate) fn display_client(&self) -> Arc<crate::transport::SubcRunnerClient> {
        Arc::clone(&self.inner.client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processing_interval_excludes_worker_queue_wait() {
        let arrived = Instant::now();
        let worker_started = arrived + Duration::from_secs(30);
        let finished = worker_started + Duration::from_millis(12);
        assert_eq!(processing_ms(worker_started, finished), 12);
        assert_eq!(processing_ms(worker_started, worker_started), 0);
        assert_eq!(processing_ms(worker_started, arrived), 0);
    }
}
