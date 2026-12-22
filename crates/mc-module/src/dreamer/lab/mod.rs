//! One unscheduled dreamer experiment using frozen inputs. Its only write to
//! the live context store is the attribution fact of the session it starts:
//! the record that says which task and project that session's model cost
//! belongs to ([`crate::attribution`]).

pub(crate) mod facts;
pub(crate) mod frozen;
pub(crate) mod git;
mod history_record;
mod persona;
mod ranking;
mod second_look;
mod spec;
#[cfg(test)]
#[path = "lab_tests.rs"]
mod tests;
#[cfg(test)]
pub(crate) use tests::tool_text_variants;
pub(crate) mod verdicts;
pub(crate) use spec::UNCAPPED_STEPS;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cortexkit_persona::{
    AgentContext, Demand, EnvContext, HarnessContext, ModelContext, OsName, RenderContext,
};
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_llm_runner::service_tier::ServiceTier;
use cortexkit_role_routing::select::SelectRequest;
use cortexkit_role_tool_provider::catalog::{
    self, composition_digest, CatalogAnswer, CatalogRequest, SystemTextItem,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::attribution::{Attribution, Purpose};
use crate::child_scopes::{WorkerScope, WorkerScopeGuard, LAB_WORKER_SCOPE};
use crate::client::{Child, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::{self, Router};
use crate::search::lab::{History, HistoryScope, PersonSnapshot, ORDER_REMOVED};
use crate::summary::fit::Window;
use crate::summary::run::{ObservedSend, PlanRun};

use super::tasks::keeper::bench;
use super::{plan, run};
use spec::{Route, Spec, Tool};

/// Only the lab can authorize searching the operator's frozen store without
/// excluding rows that a memory pack keeps private from other packs.
#[derive(Clone, Copy)]
pub(crate) struct FrozenMemoryRead<'a>(&'a rusqlite::Connection);

impl<'a> FrozenMemoryRead<'a> {
    pub(crate) fn connection(self) -> &'a rusqlite::Connection {
        self.0
    }
}

static RUNS: AtomicU64 = AtomicU64::new(0);
pub(crate) const AFT_PROVIDER: &str = "aft";
const HISTORY_SEARCH_TIMEOUT: &str = "history_search timed out; narrow the query";
type Snapshot = Arc<Mutex<PersonSnapshot>>;
type SnapshotReady = tokio::sync::watch::Receiver<Option<Result<Snapshot, String>>>;
const OWN_NAMES: [&str; 5] = [
    "git_read",
    "memory_search",
    "history_search",
    "history_read",
    "submit",
];
const READER_NAMES: [&str; 9] = [
    "read",
    "grep",
    "glob",
    "outline",
    "zoom",
    "search",
    "aft_outline",
    "aft_zoom",
    "aft_search",
];

#[derive(Default)]
pub(crate) struct Registry {
    children: Mutex<HashMap<String, (Child, Arc<Lab>)>>,
    active_outputs: Mutex<HashSet<PathBuf>>,
}

impl Registry {
    pub(crate) fn get(
        &self,
        route: &crate::route::Route,
    ) -> Result<Arc<Lab>, super::ChildRouteMiss> {
        use super::ChildRouteMiss;
        let children = self.children.lock().expect("lab sessions");
        let (child, lab) = children
            .get(&route.session.session)
            .ok_or(ChildRouteMiss::Unregistered)?;
        if route.session.runner != child.session.runner {
            return Err(ChildRouteMiss::Session);
        }
        if route.workdir != child.project_root {
            return Err(ChildRouteMiss::Workdir);
        }
        Ok(lab.clone())
    }

    fn register(&self, child: Child, lab: Arc<Lab>) -> Registered<'_> {
        let id = child.session.session.clone();
        self.children
            .lock()
            .expect("lab sessions")
            .insert(id.clone(), (child, lab));
        Registered(self, id)
    }

    fn reserve(self: &Arc<Self>, folder: &Path) -> Result<Permit, String> {
        let mut active_outputs = self.active_outputs.lock().expect("active lab outputs");
        if !active_outputs.insert(folder.to_owned()) {
            return Err(format!(
                "a dreamer lab is already using out_dir: {}",
                folder.display()
            ));
        }
        Ok(Permit(self.clone(), folder.to_owned()))
    }
}

struct Permit(Arc<Registry>, PathBuf);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0
            .active_outputs
            .lock()
            .expect("active lab outputs")
            .remove(&self.1);
    }
}

pub(super) struct Registered<'a>(&'a Registry, String);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.0
            .children
            .lock()
            .expect("lab sessions")
            .remove(&self.1);
    }
}

pub(crate) struct Lab {
    spec: Spec,
    context: String,
    memories: frozen::Memories,
    persona: persona::Persona,
    store: Mutex<rusqlite::Connection>,
    history: History,
    history_record: Mutex<history_record::Record>,
    person_snapshot: tokio::sync::OnceCell<SnapshotReady>,
    embedding: Option<crate::embedding::Provider>,
    ranking: ranking::Runtime,
    tools: Vec<Value>,
    submission: Mutex<verdicts::State>,
    second_look: bool,
    called_tool: AtomicBool,
    stopped: AtomicBool,
}

pub(crate) enum CommandStart {
    Lab(Box<Start>),
    KeeperBench(Box<bench::Start>),
}

impl CommandStart {
    pub(crate) async fn load(
        path: &Path,
        live: &Path,
        registry: Arc<Registry>,
    ) -> Result<Self, String> {
        let (input, db) = (path.to_owned(), live.to_owned());
        let value = validate_with_limit(Duration::from_secs(15), move |_| {
            bench_json::<Value>(&input, &db)
        })
        .await;
        if let Some(value) = value
            .ok()
            .filter(|value| value.get("keeper_bench").is_some())
        {
            let request = serde_json::from_value(value).map_err(|error| error.to_string())?;
            return bench::Start::load(request, live)
                .await
                .map(Box::new)
                .map(Self::KeeperBench);
        }
        Start::load(path, live, registry)
            .await
            .map(Box::new)
            .map(Self::Lab)
    }

    pub(crate) fn out_dir(&self) -> &Path {
        match self {
            Self::Lab(lab) => lab.out_dir(),
            Self::KeeperBench(bench) => bench.out_dir(),
        }
    }

    pub(crate) async fn execute_with<C: RunnerClient + Router>(
        self,
        client: Arc<C>,
        registry: Arc<Registry>,
        attribution_db: Arc<ContextDb>,
        search_settings: impl FnOnce(
                &Path,
                &str,
            ) -> (
                Option<crate::embedding::Provider>,
                crate::search::rerank::Reranker,
            ) + Send
            + 'static,
    ) {
        match self {
            Self::Lab(lab) => {
                lab.execute_with(client, registry, attribution_db, search_settings)
                    .await
            }
            Self::KeeperBench(bench) => bench.execute(client.as_ref()).await,
        }
    }
}

pub(crate) fn bench_input(path: &Path, live: &Path) -> Result<PathBuf, String> {
    let path = path
        .canonicalize()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    spec::reject_live(&path, live)?;
    Ok(path)
}

pub(crate) fn bench_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    live: &Path,
) -> Result<T, String> {
    if !path.is_absolute() {
        return Err(format!("expected an absolute path: {}", path.display()));
    }
    let path = bench_input(path, live)?;
    if !path.is_file() {
        return Err(format!("expected a regular file: {}", path.display()));
    }
    let text = spec::read_text(&path, 1024 * 1024)?;
    serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
}

pub(crate) struct Start {
    spec: Spec,
    live: PathBuf,
    related: frozen::Related,
    history_shown: BTreeSet<String>,
    prior_facts: Vec<facts::Fact>,
    earlier: Option<BTreeMap<i64, verdicts::Verdict>>,
    selection: Option<second_look::Selection>,
    permit: Option<Permit>,
}

impl Start {
    pub(crate) async fn load(
        path: &Path,
        live: &Path,
        registry: Arc<Registry>,
    ) -> Result<Self, String> {
        let (path, live) = (path.to_owned(), live.to_owned());
        let runtime = tokio::runtime::Handle::current();
        validate_with_limit(Duration::from_secs(15), move |deadline| {
            let spec = runtime.block_on(async {
                tokio::time::timeout_at(deadline, Spec::load(&path, &live))
                    .await
                    .map_err(|_| VALIDATION_TIMEOUT.to_owned())?
            })?;
            let prior_facts = facts::load(&spec.facts_from, &spec.root, &live)?;
            let earlier = spec
                .second_look
                .as_ref()
                .map(|look| second_look::load(&look.verdicts_from, &spec.root, &live))
                .transpose()?;
            let related = frozen::Related::load(&spec, deadline.into())?;
            let history_shown = if spec.history_shown.is_empty() {
                BTreeSet::new()
            } else {
                let mut store = frozen::open(&spec.store)?;
                frozen::search_until(&mut store, deadline.into(), VALIDATION_TIMEOUT, |conn| {
                    HistoryScope::shown_summaries(
                        conn,
                        &spec.project,
                        spec.history_sessions.as_deref(),
                        &spec.history_shown,
                    )
                })?
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(VALIDATION_TIMEOUT.into());
            }
            let permit = registry.reserve(&spec.out_dir)?;
            spec.prepare_output()?;
            Ok(Self {
                spec,
                live,
                related,
                history_shown,
                prior_facts,
                earlier,
                selection: None,
                permit: Some(permit),
            })
        })
        .await
    }

    pub(crate) fn out_dir(&self) -> &Path {
        &self.spec.out_dir
    }

    pub(crate) async fn execute_with<C: RunnerClient + Router>(
        mut self,
        client: Arc<C>,
        registry: Arc<Registry>,
        attribution_db: Arc<ContextDb>,
        search_settings: impl FnOnce(
                &Path,
                &str,
            ) -> (
                Option<crate::embedding::Provider>,
                crate::search::rerank::Reranker,
            ) + Send
            + 'static,
    ) {
        let start = Instant::now();
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.spec.deadline_minutes * 60);
        // Keep the reservation until both the artifact writer and scope teardown finish.
        let permit = Arc::new(self.permit.take());
        let out = self.spec.out_dir.clone();
        let service_tier_requested = self.spec.service_tier;
        let mut ids = self.spec.memory_ids.clone();
        let session_binding = json!({
            "root": self.spec.session_root(),
            "reason": if self.spec.single_checkout().is_some() { "single checkout" } else { "multiple checkouts; use the lab root" },
        });
        let mut observed = Observed::default();
        let mut loaded = None;
        let mut second_look = None;
        let outcome = tokio::time::timeout_at(deadline, async {
            let search_client = client.clone();
            let (mut start, embedding, reranker) = tokio::task::spawn_blocking(move || {
                let (embedding, reranker) = search_settings(&self.spec.root, &self.spec.project);
                (self, embedding, reranker)
            })
            .await
            .map_err(|e| run::LabEnd::Error(e.to_string()))?;
            start.selection = second_look::select(&start, embedding.as_ref())
                .await
                .map_err(run::LabEnd::Refused)?;
            if let Some(selection) = start.selection.as_ref() {
                ids.clone_from(&selection.ids);
                second_look = Some(selection.report.clone());
                if ids.is_empty() {
                    return Ok(());
                }
            }
            let lab = tokio::task::spawn_blocking(move || {
                let mut lab = Lab::load(start, embedding)?;
                lab.ranking = ranking::Runtime::new(search_client, reranker);
                Ok::<_, String>(lab)
            })
            .await
            .map_err(|e| run::LabEnd::Error(e.to_string()))?
            .map_err(run::LabEnd::Refused)?;
            let lab = loaded.insert(Arc::new(lab));
            lab.execute(
                client.as_ref(),
                registry.as_ref(),
                attribution_db.as_ref(),
                &mut observed,
                deadline,
            )
            .await
        })
        .await;
        if let Some(lab) = &loaded {
            lab.stopped.store(true, Ordering::Release);
        }
        let worker_guard = observed.worker_scope.take();
        let worker_scope = worker_guard.as_ref().map(|guard| &guard.0);
        let (stop, error) = match outcome {
            Err(_) => {
                in_child_scope(worker_scope, observed.cancel(client.as_ref())).await;
                ("deadline", None)
            }
            Ok(answer) => match answer {
                Ok(()) if second_look.is_some() && ids.is_empty() => ("no_touched_memories", None),
                Ok(()) => ("model_finished", None),
                Err(run::LabEnd::StepCap) => ("step_cap", None),
                Err(run::LabEnd::AccountLimit(e)) => ("account_limit", Some(e)),
                Err(run::LabEnd::Refused(e)) => ("refusal", Some(e)),
                Err(run::LabEnd::Error(e)) => ("error", Some(e)),
            },
        };
        // Reader cleanup has its own budget after the review's deadline.
        let cleanup_started = tokio::time::Instant::now();
        observed.readers.finish(client.as_ref()).await;
        let deadline = deadline + cleanup_started.elapsed();
        let write_permit = permit.clone();
        let finished = tokio::task::spawn_blocking(move || {
            let _permit = write_permit;
            let history_session_ids_skipped = loaded.as_ref().and_then(|lab| {
                searches_history(&lab.spec).then(|| lab.history.skipped_session_ids())
            });
            let history_session_map = loaded
                .as_ref()
                .map_or_else(|| json!({}), |lab| json!(lab.history.scope.report()));
            let origins_outside_scope = loaded
                .as_ref()
                .map_or(0, |lab| lab.memories.origins_outside_scope);
            let ranking = loaded
                .as_ref()
                .map(|lab| lab.ranking.report(lab.spec.rerank));
            let (missing, facts) = loaded.as_ref().map_or((ids, 0), |lab| {
                let state = lab.submission.lock().expect("lab submission");
                (
                    verdicts::missing(&lab.spec.memory_ids, &state.verdicts),
                    state.facts.len(),
                )
            });
            let request_error = observed.write_request(&out).err();
            let (stop, error) = if let Some(error) = request_error {
                (if stop == "deadline" { stop } else { "error" }, Some(error))
            } else if stop == "model_finished" && tokio::time::Instant::now() >= deadline {
                ("deadline", None)
            } else {
                (stop, error)
            };
            let mut result = observed.result(stop, missing, error, start.elapsed().as_millis());
            if let Some(tier) = service_tier_requested {
                result["service_tier_requested"] = json!(tier);
            }
            result["session_binding"] = session_binding;
            result["history_session_map"] = history_session_map;
            result["origins_outside_scope"] = json!(origins_outside_scope);
            result["facts"] = json!(facts);
            if let Some(look) = second_look.as_deref() {
                result["second_look"] = json!(look);
            }
            if let Some(skipped) = history_session_ids_skipped {
                result["history_session_ids_skipped"] = json!(skipped);
            }
            if let Some(ranking) = ranking {
                result["rerank"] = ranking;
            }
            verdicts::write_json(&out, "run.json", &result)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result);
        if let Err(error) = finished {
            tracing::info!(%error, "ck-mc: dreamer lab could not record the result");
        }
        if let Some(worker_scope) = worker_scope {
            if let Err(error) = client.end_worker_scope(worker_scope).await {
                tracing::warn!(%error, "ck-mc: dreamer lab could not end its Worker scope");
            }
        }
        drop(worker_guard);
        drop(permit);
    }
}

const VALIDATION_TIMEOUT: &str = "dreamer lab validation timed out";

async fn in_child_scope<T>(scope: Option<&Arc<WorkerScope>>, run: impl Future<Output = T>) -> T {
    match scope {
        Some(scope) => LAB_WORKER_SCOPE.scope(scope.clone(), run).await,
        None => run.await,
    }
}

async fn validate_with_limit<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce(tokio::time::Instant) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let deadline = tokio::time::Instant::now() + limit;
    tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || work(deadline)),
    )
    .await
    .map_err(|_| VALIDATION_TIMEOUT.to_owned())?
    .map_err(|e| e.to_string())?
}

impl Lab {
    fn load(start: Start, embedding: Option<crate::embedding::Provider>) -> Result<Self, String> {
        let Start {
            mut spec,
            live,
            related,
            history_shown,
            prior_facts,
            earlier,
            selection,
            ..
        } = start;
        if spec.tools.contains(&Tool::Sidekick) {
            WorkerScope::check_project_id(&spec.project).map_err(|error| error.to_string())?;
        }
        spec::reject_live(&spec.store, &live)?;
        let store = frozen::open(&spec.store)?;
        let history = History::for_lab(
            &store,
            &spec.project,
            spec.history_sessions.as_deref(),
            searches_history(&spec),
        )?
        .with_excerpt_chars(spec.history_excerpt_chars);
        let newest_message = if spec.tools.contains(&Tool::Submit) {
            facts::newest_message(&store)?
        } else {
            None
        };
        let second_look = selection.map(|selection| {
            spec.memory_ids = selection.ids;
            selection.report
        });
        let reasons = second_look
            .as_ref()
            .zip(earlier.as_ref())
            .map(|(report, earlier)| second_look::Reasons {
                report,
                earlier,
                facts: &prior_facts,
            });
        let memories = frozen::memories(&store, &spec, &history.scope, &related, reasons.as_ref())?;
        let mut context = spec.context()?;
        facts::append_context(&mut context, &prior_facts);
        let persona = persona::Persona::load(&spec, &live)?;
        let tools = tool_definitions(&spec, &history.scope)?;
        Ok(Self {
            spec,
            context,
            memories,
            persona,
            store: Mutex::new(store),
            history,
            history_record: Mutex::new(history_record::Record {
                opened: history_shown,
                ..history_record::Record::default()
            }),
            person_snapshot: tokio::sync::OnceCell::new(),
            embedding,
            ranking: ranking::Runtime::default(),
            tools,
            submission: Mutex::new(verdicts::State {
                newest_message,
                ..verdicts::State::default()
            }),
            second_look: second_look.is_some(),
            called_tool: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        })
    }

    async fn execute<C: RunnerClient + Router>(
        self: &Arc<Self>,
        client: &C,
        registry: &Registry,
        attribution_db: &ContextDb,
        observed: &mut Observed,
        deadline: tokio::time::Instant,
    ) -> Result<(), run::LabEnd> {
        let root = self
            .spec
            .session_root()
            .to_str()
            .ok_or_else(|| run::LabEnd::Refused("session root must be UTF-8".into()))?;
        let reader = if self.spec.tools.contains(&Tool::Reader) {
            Some(
                plan::select_reader_before(client, root, Some(deadline))
                    .await
                    .map_err(run::LabEnd::Refused)?,
            )
        } else {
            None
        };
        let id = format!(
            "lab-{}-{}-{}",
            std::process::id(),
            crate::memory_writes::now_ms(),
            RUNS.fetch_add(1, Ordering::Relaxed)
        );
        let worker_scope = self
            .spec
            .tools
            .contains(&Tool::Sidekick)
            .then(|| WorkerScope::new(root, &self.spec.project, &id))
            .transpose()
            .map_err(|error| run::LabEnd::Refused(error.to_string()))?;
        let demand = &routing::LAB_DEMAND;
        let purpose = Purpose::dream(demand.kind, Some(&self.spec.project));
        let job = run::TaskRun {
            demand,
            run_id: &id,
            project_root: root,
            reader: reader.as_deref(),
            remaining_tokens: u64::MAX,
            attribution: Some(Attribution {
                db: attribution_db,
                purpose: &purpose,
            }),
        };
        observed.worker_scope = worker_scope.clone().map(WorkerScopeGuard);
        let result = in_child_scope(
            worker_scope.as_ref(),
            run::run_lab(client, &job, self, registry, observed, deadline),
        )
        .await;
        // When the Worker scope was refused, the runner cannot be reached
        // under it, and capability discovery then reports that the runner
        // does not support plans. Report the scope refusal, which is the cause.
        if result.is_err() {
            if let Some(Err(error)) = worker_scope.as_ref().map(|scope| scope.check_live()) {
                return Err(run::LabEnd::Refused(error.to_string()));
            }
        }
        result
    }

    pub(super) fn route_select(&self, select: &mut SelectRequest) {
        match &self.spec.route {
            Some(Route::Demand { iq, eq }) => {
                select.requirements.iq = *iq;
                select.requirements.eq = Some(*eq);
            }
            Some(Route::Pin(pin)) => select.pin = Some(pin.clone()),
            None => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn prepare<C: RunnerClient>(
        self: &Arc<Self>,
        client: &C,
        child: &Child,
        reader: Option<&str>,
        model: &ModelRef,
        window: Window,
        output_tokens: u64,
        deadline: tokio::time::Instant,
    ) -> Result<Prepared, String> {
        let mut tools: BTreeMap<String, bool> = OWN_NAMES
            .into_iter()
            .chain(READER_NAMES)
            .chain([plan::SIDEKICK_NAME])
            .map(|name| (name.into(), false))
            .collect();
        let mut reader_tools = Vec::new();
        let mut tool_guidance = BTreeMap::from([
            (AFT_PROVIDER, String::new()),
            (plan::SIDEKICK_PROVIDER, String::new()),
        ]);
        let mut tool_guidance_digests = None;
        let mut providers = BTreeMap::new();
        let mut tool_items = Vec::new();
        if let Some(reader) = reader {
            let preset = plan::reader_preset();
            let catalog = if reader == AFT_PROVIDER {
                let request = CatalogRequest::default()
                    .with_preset(preset)
                    .with_system_text(SystemTextItem::default().with_preset(preset));
                client.lab_tool_catalog(child, reader, &request).await
            } else {
                client.tool_catalog(child, reader, Some(preset)).await
            }
            .map_err(|e| e.to_string())?;
            let definitions = plan::reader_tools(reader, &catalog)?;
            if reader == AFT_PROVIDER {
                let (text, digests) = reader_guidance(reader, preset, &catalog, &definitions)?;
                tool_guidance.insert(AFT_PROVIDER, text.to_owned());
                tool_guidance_digests = Some(json!({(AFT_PROVIDER): digests}));
            }
            for tool in &definitions {
                tools.insert(tool.name.clone(), true);
            }
            for tool in &catalog.tools {
                reader_tools.push(serde_json::to_value(tool).map_err(|e| e.to_string())?);
            }
            providers.insert(reader, composition_tools(definitions));
            tool_items.push(json!({"provider": reader, "preset": preset, "params":{}}));
        }
        let mut sidekick_catalog = None;
        let checkout_paths = if self.spec.tools.contains(&Tool::Sidekick) {
            // Sidekick starts its own reader runs on a separate route; the
            // service tier for the lab run is not part of the tool configuration.
            let default_root = self
                .spec
                .single_checkout()
                .map(sidekick_checkout)
                .transpose()?;
            let sidekick = plan::sidekick_tool(client, child, default_root, deadline).await?;
            if tools.insert(sidekick.tool.name.clone(), true) == Some(true)
                || providers.contains_key(plan::SIDEKICK_PROVIDER)
            {
                return Err("the reader and the sidekick preset overlap".into());
            }
            providers.insert(
                plan::SIDEKICK_PROVIDER,
                composition_tools(vec![sidekick.tool]),
            );
            tool_items.push(sidekick.item);
            sidekick_catalog = Some(SidekickCatalog {
                digest: sidekick.catalog_digest,
                guidance_bytes: sidekick.guidance.len(),
            });
            tool_guidance.insert(plan::SIDEKICK_PROVIDER, sidekick.guidance);
            if default_root.is_some() {
                Vec::new()
            } else {
                self.spec
                    .checkouts
                    .values()
                    .map(|path| sidekick_checkout(path).map(str::to_owned))
                    .collect::<Result<Vec<_>, _>>()?
            }
        } else {
            Vec::new()
        };
        let mut own = Vec::new();
        for tool in &self.tools {
            let name = tool["name"].as_str().expect("lab tool name");
            if tools.insert(name.into(), true) == Some(true) {
                return Err(format!("the reader and lab both serve {name}"));
            }
            own.push(plan::ReaderTool {
                name: name.into(),
                capabilities: Vec::new(),
            });
        }
        providers.insert(crate::MODULE_ID, composition_tools(own));
        let preset = crate::catalog::Preset::Dreamer.as_str();
        if !self.tools.is_empty() {
            tool_items.push(json!({"provider": crate::MODULE_ID, "preset": preset, "params":{}}));
        }
        let (iq, eq) = match self.spec.route {
            Some(Route::Demand { iq, eq }) => (iq, eq),
            _ => (routing::LAB_DEMAND.iq, 0),
        };
        let context = RenderContext {
            agent: AgentContext {
                project: Some(self.spec.project.clone()),
                role: "lab".into(),
                name: None,
                agent_id: None,
                workspace: None,
            },
            model: ModelContext {
                provider: model.provider.clone(),
                id: model.model.clone(),
                variant: model.variant.clone().unwrap_or_else(|| "default".into()),
                family: None,
            },
            harness: HarnessContext {
                id: child.session.harness.clone(),
                capabilities: BTreeMap::new(),
            },
            demand: Demand { iq, eq },
            env: EnvContext {
                os: os(),
                timezone: "UTC".into(),
                locale: "en".into(),
            },
            ..RenderContext::default()
        };
        let owned = self.clone();
        let (system, prompt) = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let (system, mut prompt) = owned.persona.render(
                context,
                tools,
                &checkout_paths,
                persona::FirstMessage {
                    context_text: &owned.context,
                    memories_text: &owned.memories.text,
                    second_look: owned.second_look,
                },
                &tool_guidance,
            )?;
            if system.trim().is_empty() || prompt.trim().is_empty() {
                return Err("the lab system text and first message must not be empty".into());
            }
            if let Some(legend) = owned.history.scope.legend() {
                prompt.push_str("\n\n");
                prompt.push_str(&legend);
            }
            if !window.admits(output_tokens, &system, &prompt) {
                return Err("the exact lab request does not fit the selected model".into());
            }
            Ok((system, prompt))
        })
        .await
        .map_err(|e| e.to_string())??;
        let composition = json!({"providers": providers.into_iter().map(|(provider, tools)| json!({"provider":provider,"tools":tools})).collect::<Vec<_>>(),"step_transform_items":[]});
        let digest = composition_digest(&composition).map_err(|e| e.to_string())?;
        let plan = json!({
            "composition":composition, "composition_digest":digest, "step_transform_items":[],
            "system_text_items":[{"provider":crate::MODULE_ID,"preset":preset,"params":{crate::catalog::DREAMER_TEXT_PARAM:system}}],
            "tool_items":tool_items
        });
        Ok(Prepared {
            system,
            prompt,
            reader_tools,
            tool_guidance_digests,
            sidekick_catalog,
            service_tier: self.spec.service_tier,
            plan: PlanRun {
                plan: plan.as_object().expect("lab plan object").clone(),
                max_steps: self.spec.step_cap,
            },
        })
    }

    pub(super) fn register<'a>(
        self: &Arc<Self>,
        registry: &'a Registry,
        child: &Child,
    ) -> Registered<'a> {
        self.ranking.bind(&child.session);
        registry.register(child.clone(), self.clone())
    }

    pub(crate) fn tools(&self) -> &[Value] {
        &self.tools
    }

    pub(crate) fn note_tool_call(&self) {
        self.called_tool.store(true, Ordering::Release);
    }

    pub(super) fn called_tool(&self) -> bool {
        self.called_tool.load(Ordering::Acquire)
    }

    pub(super) fn reader_input_tokens_max(&self) -> u64 {
        self.spec.reader_input_tokens_max
    }

    fn active_merge(&self, conn: &rusqlite::Connection, id: i64) -> Result<bool, String> {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM memories WHERE id=?1 AND level='project' AND owner_id=?2
              AND status IN ('active','permanent') AND superseded_by_memory_id IS NULL
              AND (expires_at IS NULL OR expires_at > ?3))",
            rusqlite::params![id, self.spec.project, crate::memory_writes::now_ms()],
            |row| row.get(0),
        )
        .map_err(|e| format!("checking merge destination {id}: {e}"))
    }

    pub(crate) async fn tool(self: Arc<Self>, name: &str, input: Value) -> Result<String, String> {
        if self.stopped.load(Ordering::Acquire) {
            return Err("the dreamer lab has ended".into());
        }
        if !self
            .tools
            .iter()
            .any(|tool| tool["name"].as_str() == Some(name))
        {
            return Err(format!("this lab does not offer {name}"));
        }
        match name {
            "git_read" => {
                let single = self.spec.single_checkout();
                if single.is_some() && input.get("checkout").is_some() {
                    return Err("git_read uses the session checkout; omit checkout".into());
                }
                let request: git::Request =
                    serde_json::from_value(input).map_err(|e| format!("git_read: {e}"))?;
                let root = if let Some(root) = single {
                    root
                } else {
                    let checkout = request
                        .checkout
                        .as_deref()
                        .ok_or("git_read requires checkout when a lab has several checkouts")?;
                    self.spec
                        .checkouts
                        .get(checkout)
                        .ok_or_else(|| format!("unknown checkout {checkout:?}"))?
                };
                request.read(root).await
            }
            "submit" => self.submit(input).await,
            "memory_search" => self.memory_search(input).await,
            "history_search" => self.history_search(input, false).await,
            "history_read" => self.history_read(input).await,
            _ => Err(format!("unknown lab tool {name}")),
        }
    }

    async fn memory_search(self: Arc<Self>, input: Value) -> Result<String, String> {
        const TIMEOUT: &str = "memory_search timed out; narrow the query";
        let deadline = Instant::now() + frozen::SEARCH_LIMIT;
        let embedded = tokio::time::timeout_at(
            deadline.into(),
            embed(self.embedding.as_ref(), query_text(&input)),
        )
        .await
        .map_err(|_| TIMEOUT.to_owned())?;
        let budget_blocked = embedded.budget_blocked;
        self.read_frozen(deadline, TIMEOUT, move |lab, conn| {
            crate::search::lab::memory_search(
                FrozenMemoryRead(conn),
                &lab.spec.project,
                &input,
                semantic(&embedded),
            )
        })
        .await
        .map(|answer| crate::spend::with_notice(answer, budget_blocked))
    }

    async fn history_search(
        self: Arc<Self>,
        input: Value,
        summaries_only: bool,
    ) -> Result<String, String> {
        self.history_search_until(
            input,
            summaries_only,
            tokio::time::Instant::now() + frozen::SEARCH_LIMIT,
        )
        .await
    }

    async fn history_search_until(
        self: Arc<Self>,
        input: Value,
        summaries_only: bool,
        deadline: tokio::time::Instant,
    ) -> Result<String, String> {
        if input.get("order").is_some() {
            return Err(ORDER_REMOVED.into());
        }
        let created = input
            .get("about_memory")
            .map(|id| {
                id.as_i64()
                    .and_then(|id| self.memories.created.get(&id).copied())
                    .ok_or("about_memory must name a memory in your set")
            })
            .transpose()?
            .filter(|created| *created != 0);
        const TIMEOUT: &str = HISTORY_SEARCH_TIMEOUT;
        let query = query_text(&input).to_owned();
        let (embedded, scorer, people) = tokio::join!(
            tokio::time::timeout_at(deadline, embed(self.embedding.as_ref(), &query)),
            async {
                if self.spec.rerank {
                    self.ranking.prepare(&query, deadline).await
                } else {
                    Err(crate::search::rerank::Skipped("disabled".into()))
                }
            },
            self.person_snapshot(deadline.into_std()),
        );
        let embedded = embedded.map_err(|_| TIMEOUT.to_owned())?;
        let mut budget_blocked = embedded.budget_blocked;
        let people = people?;
        let input = Arc::new(input);
        let prepare = |embedded, pool| {
            let (people, input) = (people.clone(), input.clone());
            self.clone()
                .read_frozen(deadline.into_std(), TIMEOUT, move |lab, conn| {
                    let mut people = people.lock().expect("lab person snapshot");
                    frozen::search_with_limit(
                        &mut people.index,
                        deadline
                            .into_std()
                            .saturating_duration_since(Instant::now()),
                        TIMEOUT,
                        |people| {
                            lab.history.prepare(
                                conn,
                                &input,
                                semantic(&embedded),
                                pool,
                                summaries_only,
                                people,
                            )
                        },
                    )
                })
        };
        let pool = (!budget_blocked)
            .then(|| scorer.as_ref().ok().map(ranking::Scorer::pool))
            .flatten();
        let mut prepared = prepare(embedded, pool).await?;
        if !budget_blocked {
            if let Ok(scorer) = &scorer {
                if scorer.apply(&query, &mut prepared, deadline).await {
                    budget_blocked = true;
                    prepared = prepare(QueryEmbedding::default(), None).await?;
                }
            }
        }
        let reason = if budget_blocked {
            crate::spend::SKIPPED
        } else {
            scorer
                .as_ref()
                .err()
                .map_or("no_candidates", |reason| reason.0.as_str())
        };
        let mut record = self.history_record.lock().expect("lab history record");
        let result = prepared.render(
            &self.history.scope,
            self.spec.relevance_floor,
            summaries_only,
            created,
            |reference| record.mark(reference),
            reason,
        );
        #[derive(Serialize)]
        struct Line<'a> {
            query: &'a str,
            #[serde(flatten)]
            result: crate::search::lab::SearchLog,
        }
        history_record::log(
            &self.spec.out_dir,
            &Line {
                query: &query,
                result: result.log,
            },
        )?;
        record.shown.extend(result.shown);
        Ok(crate::spend::with_notice(result.text, budget_blocked))
    }

    async fn person_snapshot(self: &Arc<Self>, deadline: Instant) -> Result<Snapshot, String> {
        let mut ready = self
            .person_snapshot
            .get_or_init(|| async {
                let (send, receive) = tokio::sync::watch::channel(None);
                let lab = self.clone();
                // The build uses its own connection. A tool timeout leaves it in
                // flight for the next search without blocking reads of the store.
                tokio::task::spawn_blocking(move || {
                    let snapshot = frozen::open(&lab.spec.store).and_then(|conn| {
                        let snapshot = PersonSnapshot::build(&conn, &lab.history, || {
                            lab.stopped.load(Ordering::Acquire)
                        })?;
                        history_record::log(
                            &lab.spec.out_dir,
                            &json!({"person_snapshot":snapshot.stats}),
                        )?;
                        Ok(Arc::new(Mutex::new(snapshot)))
                    });
                    drop(lab);
                    let _ = send.send(Some(snapshot));
                });
                receive
            })
            .await
            .clone();
        let snapshot = tokio::time::timeout_at(deadline.into(), ready.wait_for(Option::is_some))
            .await
            .map_err(|_| HISTORY_SEARCH_TIMEOUT.to_owned())?
            .map_err(|_| HISTORY_SEARCH_TIMEOUT.to_owned())?;
        snapshot.as_ref().expect("snapshot build finished").clone()
    }

    async fn history_read(self: Arc<Self>, input: Value) -> Result<String, String> {
        let read = self
            .clone()
            .read_frozen(
                Instant::now() + frozen::SEARCH_LIMIT,
                "history_read timed out; narrow the date range",
                move |lab, conn| {
                    crate::search::lab::history_read(
                        conn,
                        &lab.spec.project,
                        &lab.history.scope,
                        &input,
                    )
                },
            )
            .await?;
        let mut record = self.history_record.lock().expect("lab history record");
        record.opened.extend(read.opened);
        record.opened_people.extend(read.opened_person);
        Ok(read.text)
    }

    async fn read_frozen<T: Send + 'static>(
        self: Arc<Self>,
        deadline: Instant,
        timed_out: &'static str,
        work: impl FnOnce(&Self, &rusqlite::Connection) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let task = tokio::task::spawn_blocking(move || {
            let mut conn = self.store.lock().expect("frozen store");
            frozen::search_with_limit(
                &mut conn,
                deadline.saturating_duration_since(Instant::now()),
                timed_out,
                |conn| work(&self, conn),
            )
        });
        tokio::time::timeout_at(deadline.into(), task)
            .await
            .map_err(|_| timed_out.to_owned())?
            .map_err(|e| e.to_string())?
    }

    async fn submit(self: Arc<Self>, input: Value) -> Result<String, String> {
        let lab = self.clone();
        let verdicts::Submission {
            mut reply,
            challenges,
        } = tokio::task::spawn_blocking(move || {
            let mut current = lab.submission.lock().expect("lab submission");
            if lab.stopped.load(Ordering::Acquire) {
                return Err("the dreamer lab has ended".into());
            }
            let conn = lab.store.lock().expect("frozen store");
            let record = lab.history_record.lock().expect("lab history record");
            verdicts::submit(
                &lab.spec.out_dir,
                &lab.spec.memory_ids,
                &mut current,
                input,
                lab.spec.confirm_record_removals,
                |id| lab.active_merge(&conn, id),
                &|reference| {
                    let reference = match reference {
                        verdicts::HistoryRef::Citation(citation) => {
                            Some(lab.history.scope.verdict_citation(
                                &conn,
                                &lab.spec.project,
                                citation,
                            )?)
                        }
                        verdicts::HistoryRef::Fact(citation) => Some(lab.history.scope.citation(
                            &conn,
                            &lab.spec.project,
                            citation,
                        )?),
                        verdicts::HistoryRef::Origin(id) => {
                            lab.memories.origins.get(&id).map(|(session, origin)| {
                                origin.reference(&lab.history.scope, session)
                            })
                        }
                    };
                    let opened = reference.as_ref().is_some_and(|reference| {
                        record.opened.contains(reference)
                            || record.opened_people.contains(reference)
                    });
                    Ok((reference, opened))
                },
            )
        })
        .await
        .map_err(|e| e.to_string())??;
        for (id, challenge) in challenges {
            if matches!(challenge, verdicts::Challenge::Evidence) {
                let (origin, summaries) = self.clone().removal_evidence(id).await;
                reply.push_str(&format!(
                    "\n\n### Memory {id}: confirmation evidence\nOrigin:\n{origin}\n\n{summaries}"
                ));
            }
            reply.push_str(&format!("\nMemory {id} is unconfirmed. Send the same verdict with `confirmed: true`, or send a different verdict."));
        }
        Ok(reply)
    }

    async fn removal_evidence(self: Arc<Self>, id: i64) -> (String, String) {
        let deadline = Instant::now() + frozen::SEARCH_LIMIT;
        let frozen = self.clone().read_frozen(deadline, "reading the origin timed out", move |lab, conn| {
            let origin = lab.memories.origins.get(&id).map(|(session, origin)| {
                Ok::<_, String>((origin.reference(&lab.history.scope, session), origin.render(conn, &lab.history.scope, session)?))
            }).transpose()?;
            let content: String = conn.query_row("SELECT content FROM memories WHERE id = ?1 AND level = 'project' AND owner_id = ?2",
                rusqlite::params![id, lab.spec.project], |row| row.get(0)).map_err(|e| format!("reading frozen memory {id}: {e}"))?;
            Ok((origin, content))
        }).await;
        match frozen {
            Ok((origin, content)) => {
                let summaries = self
                    .clone()
                    .history_search(json!({"query":content,"about_memory":id}), true)
                    .await
                    .unwrap_or_else(|error| format!("## Summaries\nUnavailable: {error}"));
                let origin = origin.map_or_else(
                    || "No origin summary could be located.".into(),
                    |(reference, origin)| {
                        self.history_record
                            .lock()
                            .expect("lab history record")
                            .opened
                            .insert(reference);
                        origin
                    },
                );
                (origin, summaries)
            }
            Err(error) => (
                format!("Unavailable: {error}"),
                "## Summaries\nUnavailable: could not read the frozen memory text.".into(),
            ),
        }
    }
}

#[derive(Default)]
pub(crate) struct QueryEmbedding {
    vector: Option<(Vec<f32>, String, String)>,
    pub(crate) budget_blocked: bool,
}

pub(crate) async fn embed(
    provider: Option<&crate::embedding::Provider>,
    query: &str,
) -> QueryEmbedding {
    let Some(provider) = provider.filter(|_| !query.is_empty()) else {
        return QueryEmbedding::default();
    };
    let (result, _) = provider.search_query_outcome(query).await;
    let budget_blocked = result
        .as_ref()
        .is_err_and(|reason| *reason == crate::embedding::SearchFailure::Budget);
    QueryEmbedding {
        vector: result
            .ok()
            .map(|vector| (vector, provider.model_id(), provider.chunk_model_id())),
        budget_blocked,
    }
}

pub(crate) fn query_text(input: &Value) -> &str {
    input["query"].as_str().unwrap_or("").trim()
}

fn sidekick_checkout(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("sidekick checkout path must be UTF-8: {}", path.display()))
}

pub(crate) fn semantic(embedded: &QueryEmbedding) -> Option<crate::search::sources::Semantic<'_>> {
    embedded
        .vector
        .as_ref()
        .map(|(vector, model, chunk)| crate::search::sources::Semantic {
            vector,
            model_id: model,
            chunk_model_id: chunk,
        })
}

pub(super) struct Prepared {
    pub system: String,
    pub prompt: String,
    reader_tools: Vec<Value>,
    tool_guidance_digests: Option<Value>,
    sidekick_catalog: Option<SidekickCatalog>,
    service_tier: Option<ServiceTier>,
    pub plan: PlanRun,
}

#[derive(Default)]
pub(super) struct Observed {
    pub model: Option<ModelRef>,
    pub route: Option<String>,
    pub child: Option<Child>,
    pub send: ObservedSend,
    pub account_limit_detail: Option<&'static str>,
    pub readers: super::sidekick::Readers,
    sidekick_catalog: Option<SidekickCatalog>,
    worker_scope: Option<WorkerScopeGuard>,
    request: Option<Value>,
    request_written_at: Option<i64>,
}

#[derive(Clone)]
struct SidekickCatalog {
    digest: String,
    guidance_bytes: usize,
}

#[derive(Serialize)]
struct Totals {
    new_input: Option<u64>,
    cached_input: Option<u64>,
    output: Option<u64>,
}

impl Observed {
    pub(super) fn record_attempt(
        &mut self,
        child: &Child,
        prepared: &Prepared,
        lab_tools: &[Value],
    ) {
        self.child = Some(child.clone());
        self.send = ObservedSend::for_dreamer_lab(prepared.service_tier);
        self.sidekick_catalog.clone_from(&prepared.sidekick_catalog);
        if self.sidekick_catalog.is_some() {
            self.readers.offered(&child.session.session);
        }
        let mut request = json!({"system_text":prepared.system, "first_message":prepared.prompt,
            "lab_tools":lab_tools, "reader_tools_at_preflight":prepared.reader_tools});
        if let Some(digests) = &prepared.tool_guidance_digests {
            request["tool_guidance_digests"] = digests.clone();
        }
        self.request = Some(request);
    }

    fn write_request(&mut self, out: &Path) -> Result<(), String> {
        // An account refusal can discard a pre-step attempt. Publish only
        // the selected child's record, so a retry never replaces the file.
        if let Some(request) = self.request.take() {
            verdicts::write_json(out, "request.json", &request)?;
            self.request_written_at = Some(crate::memory_writes::now_ms());
        }
        Ok(())
    }

    async fn cancel(&mut self, client: &impl RunnerClient) {
        let Some(child) = &self.child else {
            return;
        };
        if !self.send.finished {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            if let Some(id) = &self.send.run_id {
                let _ = tokio::time::timeout_at(deadline, client.cancel_child_run(child, id)).await;
            } else {
                let _ = self
                    .send
                    .withdraw_queued(client, child, deadline, &mut None)
                    .await;
            }
        }
    }

    fn result(
        self,
        stop: &str,
        missing: Vec<i64>,
        error: Option<String>,
        wall_time_ms: u128,
    ) -> Value {
        let total = self.send.usage.as_ref().map(|usage| Totals {
            // `input_tokens` is the uncached input; cache creation is also new work.
            new_input: match (usage.input_tokens, usage.cache_write_tokens) {
                (None, None) => None,
                (input, write) => Some(input.unwrap_or(0).saturating_add(write.unwrap_or(0))),
            },
            cached_input: usage.cached_input_tokens,
            output: usage.output_tokens,
        });
        let ended = if missing.is_empty() {
            "complete"
        } else {
            "incomplete"
        };
        let unreported = self.send.usage.as_ref().map(|usage| usage.unreported_steps);
        let session = self.child.as_ref().map(|child| &child.session);
        let mut result = json!({"model":self.model,"route":self.route,"child_session_id":session.map(|s| &s.session),"runner":session.map(|s| &s.runner),
            "sent":self.send.accepted,"request_written_at":self.request_written_at,"account_limit_detail":self.account_limit_detail,
            "sidekick_offered":self.sidekick_catalog.is_some(),
            "steps":self.send.usage.as_ref().map(|usage| usage.steps),"usage":{"total":total,"per_step":null,
                 "unreported_steps":unreported,"usage_complete":self.send.terminal_usage && unreported == Some(0),
                "per_step_unavailable":"the runner's run result reports aggregate usage only"},
            "wall_time_ms":wall_time_ms,"ended":ended,"stop":stop,"missing_ids":missing,"error":error});
        if let Some(sidekick) = self.sidekick_catalog {
            result["sidekick_catalog_digest"] = json!(sidekick.digest);
            result["sidekick_guidance_bytes"] = json!(sidekick.guidance_bytes);
        }
        if self.readers.was_offered() {
            result["sidekick_readers"] = json!(self.readers);
        }
        if let Some(tier) = self.send.lab_service_tier_applied() {
            result["service_tier_applied"] = json!(tier);
        }
        if let Some(refusal) = self.send.lab_refusal() {
            result["send_refusal"] = refusal.clone();
            if !self.send.accepted {
                result["steps"] = json!(0);
            }
        }
        result
    }
}

pub(crate) fn reader_guidance<'a>(
    provider: &str,
    preset: &str,
    answer: &'a CatalogAnswer,
    tools: &[plan::ReaderTool],
) -> Result<(&'a str, Value), String> {
    let missing =
        || format!("{provider} {preset} catalog did not return system_text.text guidance");
    let guidance = answer.system_text.as_ref().ok_or_else(missing)?;
    let text = guidance
        .text
        .as_deref()
        .filter(|text| !text.is_empty())
        .ok_or_else(missing)?;
    let expected: BTreeSet<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let actual: BTreeSet<_> = guidance
        .tool_names
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    if expected != actual {
        let missing = expected.difference(&actual).collect::<Vec<_>>();
        let unexpected = actual.difference(&expected).collect::<Vec<_>>();
        return Err(format!("{provider} {preset} catalog system_text.tool_names differs from the served tools: missing: {missing:?}; unexpected: {unexpected:?}"));
    }
    if catalog::system_text_digest(text) != guidance.item_digest {
        return Err(format!(
            "{provider} {preset} catalog system_text.item_digest does not match its text"
        ));
    }
    Ok((
        text,
        json!({"item_digest":guidance.item_digest,"preflight_digest":guidance.preflight_digest,
        "composition_digest":guidance.composition_digest}),
    ))
}

pub(crate) fn composition_tools(mut tools: Vec<plan::ReaderTool>) -> Vec<Value> {
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools
        .into_iter()
        .map(|mut tool| {
            tool.capabilities.sort();
            tool.capabilities.dedup();
            json!({"name":tool.name,"capabilities":tool.capabilities})
        })
        .collect()
}

fn os() -> OsName {
    match std::env::consts::OS {
        "macos" => OsName::Darwin,
        "linux" => OsName::Linux,
        "windows" => OsName::Windows,
        _ => OsName::Unknown,
    }
}

fn searches_history(spec: &Spec) -> bool {
    spec.tools.contains(&Tool::HistorySearch) || spec.confirm_record_removals
}

fn tool_definitions(spec: &Spec, scope: &HistoryScope) -> Result<Vec<Value>, String> {
    tool_schema(
        |tool| spec.tools.contains(&tool),
        spec.single_checkout()
            .is_none()
            .then(|| spec.checkouts.keys().map(String::as_str).collect()),
        scope,
        spec.confirm_record_removals,
        false,
    )
}

pub(crate) fn keeper_tools(names: Vec<&str>, scope: &HistoryScope) -> Result<Vec<Value>, String> {
    tool_schema(|_| true, Some(names), scope, false, true)
}

fn tool_schema(
    offers: impl Fn(Tool) -> bool,
    checkouts: Option<Vec<&str>>,
    scope: &HistoryScope,
    confirm_record_removals: bool,
    keeper: bool,
) -> Result<Vec<Value>, String> {
    let mut tools = Vec::new();
    let mut add = |name, description: &str, schema, read_only| -> Result<(), String> {
        let digest = catalog::schema_digest(&schema).map_err(|e| e.to_string())?;
        let mut tool = json!({"name":name,"description":description,"input_schema":schema,"schema_digest":digest,
            "semantics":1,"result_ops":["prepend","append"],"capabilities":[]});
        if read_only {
            tool["read_only"] = json!(true);
        }
        tools.push(tool);
        Ok(())
    };
    if offers(Tool::GitRead) {
        let mut schema = json!({"type":"object","additionalProperties":false,"required":["command"],"properties":{
            "command":{"type":"string","enum":git::commands().collect::<Vec<_>>(),"description":"Git subcommand to run, from the listed choices."},
            "refs":{"type":"array","items":{"type":"string"},"description":"List of local commit refs, such as branch names, tags or commit IDs."},
            "paths":{"type":"array","items":{"type":"string"},"description":"Literal paths relative to the checkout; blame takes one path."},
            "options":{"type":"array","items":{"type":"string","pattern":git::option_pattern()},"description":"Git flags for the chosen subcommand, one per entry. For log, also a commit count such as -3, at most 40."}
        }});
        let description = if let Some(checkouts) = checkouts {
            schema["required"] = json!(["checkout", "command"]);
            schema["properties"]["checkout"] = json!({"type":"string","enum":checkouts,"description":"Name of the lab checkout to read, from the listed choices."});
            "Read local Git history in a named lab checkout. Omitted refs default to HEAD except diff (two refs) and ls-files (none). log, show and diff take -p, --stat, --name-only and --name-status; log and show also --oneline; log also a commit count such as -3."
        } else {
            "Read local Git history in the session's project. Omitted refs default to HEAD except diff (two refs) and ls-files (none). log, show and diff take -p, --stat, --name-only and --name-status; log and show also --oneline; log also a commit count such as -3."
        };
        add("git_read", description, schema, true)?;
    }
    if offers(Tool::MemorySearch) {
        add(
            "memory_search",
            r##"Find other project memories about the same subject, or look memories up by id.

Retrieval matches by meaning as well as by words, so write `query` as the question you want answered, in a full sentence; a bare keyword stack finds less.
- "which memories say how a release tag is cut again after a failed publish?"
- Not: "release tag re-cut retry"
A query that is only memory ids ("#123" or "12, 34") returns those memories.

Returns active matches first, then archived matches marked as archived, with each memory's category, creation date, importance and text. Does not return messages, summaries or commits."##,
            json!({"type":"object","additionalProperties":false,"required":["query"],"properties":{
                "query":{"type":"string","description":"The question you want answered, as a full sentence; or memory ids."},
                "limit":{"type":"integer","minimum":1,"maximum":20,"default":10,"description":"How many memories to return, 1 to 20."}
            }}),
            true,
        )?;
    }
    if offers(Tool::HistorySearch) {
        add(
            "history_search",
            r#"Search the project's history: summaries of past work, the person's own messages, and commits, each in its own group with dates.

Retrieval matches by meaning as well as by words, so write `query` as the question you want answered, in a full sentence; a bare keyword stack finds less.
- "why did we stop publishing nightly builds?"  (a decision and its reasons)
- "when was the `retry_limit` setting renamed, and what is it called now?"  (a later change to something a memory names)
- "what did the person decide about squash merges?"  (a ruling)
- Not: "nightly build publish stop"

Each group lists the most relevant hits first, and under them the newest hits that are still about the subject. A hit is a title and a few lines, not the record: `history_read` shows a summary in full, by the hit's `ref`. `from` and `to` bound the dates. Give `about_memory` when the search is for one memory of your set; hits older than that memory are then marked."#,
            json!({"type":"object","additionalProperties":false,"required":["query"],"properties":{
                "query":{"type":"string","description":"The question you want answered, as a full sentence."},
                "from":{"type":"string","description":"Inclusive start date (YYYY-MM-DD in UTC, or a full ISO datetime)."},
                "to":{"type":"string","description":"Inclusive end date (YYYY-MM-DD in UTC, or a full ISO datetime)."},
                "limit":{"type":"integer","minimum":1,"maximum":3,"default":1,"description":"1 to 3. Each step adds 4 summaries, 4 of the person's messages and 3 commits."},
                "about_memory":{"type":"integer","description":"Id of the memory in your set that this search is for. Hits dated before that memory was written are marked."},
                "include_agent":{"type":"boolean","default":false,"description":"Also return the agent's own messages. Off by default, because summaries and the person's messages carry the decisions."}
            }}),
            true,
        )?;
    }
    if offers(Tool::HistoryRead) {
        let mut schema = json!({"type":"object","additionalProperties":false,"properties":{
            "ref":{"type":"string","description":format!("Reference to one summary, in the form {}.", scope.reference_form())},
            "from":{"type":"string","description":"Inclusive start date (YYYY-MM-DD in UTC, or a full ISO datetime)."},
            "to":{"type":"string","description":"Inclusive end date (YYYY-MM-DD in UTC, or a full ISO datetime)."},
            "offset":{"type":"integer","minimum":0,"description":"Continue a long summary from this character position; the previous result names the value."}
        }});
        // "ref" or the dates, never both: the handler refuses any other shape. The
        // schema can't say so, because Anthropic refuses a top-level oneOf, anyOf
        // or allOf in a tool's input schema.
        let dates = if let Some(labels) = scope.labels() {
            schema["properties"]["session"] = json!({"type":"string","enum":labels,"description":"History session label (such as s2) when reading by date."});
            "a `session` label with `from` and `to` dates"
        } else {
            "`from` and `to` dates"
        };
        let description = format!("Read summaries of past work in full. Give the `ref` of a `history_search` summary or of a memory's `origin`, or {dates}. The ref of a person's message from a search result also works as `ref`: you get that message and the summary of the work it belongs to.");
        add("history_read", description.as_str(), schema, true)?;
    }
    if offers(Tool::Submit) {
        let schema = if keeper {
            verdicts::keeper_schema(scope.labels().is_some())
        } else {
            verdicts::schema(confirm_record_removals, scope.labels().is_some())
        };
        add("submit", "Record verdicts for some lab memories. Every keep says in `checked` what you looked at; every other verdict gives its reasoning. You can send a verdict again; it replaces the earlier verdict for that id, and the reply lists the ids that were replaced. Use `facts` to report what you found out that other sessions should know.", schema, false)?;
    }
    Ok(tools)
}
