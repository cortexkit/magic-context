use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use cortexkit_role_compaction::read::{ReadPage, ReadRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{
    states, FinalMessage, Finish, RunError, RunReason, RunResult, RunResultRequest, RunStatus,
    RunStatusRequest,
};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_routing::limits::{LimitFrom, LimitSource, ResolvedLimits};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest};
use cortexkit_role_tool_provider::catalog::CatalogRequest;
use cortexkit_role_tool_provider::describe::RoleDescribe;
use serde_json::json;

use super::*;
use crate::child_scopes::{ChildScopes, WorkerScope};
use crate::client::ClientError;
use crate::dreamer::plan::{select_reader, Reader};
use crate::routing::DREAM_DEMANDS;
use crate::runner_capabilities::SessionRetention;
use crate::summary::run::send_and_wait_stepped;
use crate::summary::run::{send_and_wait, MAX_RETRIES};
use cortexkit_role_llm_runner::tool_calls::{ToolCallsPage, ToolCallsRequest};

#[path = "dispatch_fence.rs"]
pub(crate) mod dispatch_fence;
#[path = "run_error_policy_tests.rs"]
pub mod run_error_policy_tests;
#[cfg(test)]
#[path = "run_reformat_tests.rs"]
mod run_reformat_tests;

/// The usual reader, as chosen from a provider that can't confine it.
pub(crate) static AFT: std::sync::LazyLock<Reader> =
    std::sync::LazyLock::new(|| Reader::open("aft"));

/// How the runner ends one run.
#[derive(Clone)]
pub enum Ends {
    Reply(&'static str),
    DelayedReply(Duration),
    /// A reply whose run reports this many input tokens used.
    Spent(&'static str, u64),
    Capped,
    /// The run stopped at its step limit after this many steps: the last
    /// step asked for a tool call the limit cut off.
    StepCapped(u64),
    Error(&'static str),
    Result(Box<RunResult>),
    /// Ends with routing's full capacity (`concurrency_full`) until this
    /// reset, the way an llm-runner 0.8.51 runner ends a queued run.
    Full(u64),
    SpentFull(u64, u64),
    LabTools(Vec<serde_json::Value>),
    KeeperTools(Vec<serde_json::Value>, Box<Ends>),
    Restart {
        before: Box<Ends>,
        after: Vec<Ends>,
    },
    Active,
    NoResult,
    /// Reading the run's result panics.
    Panics,
    HeldResult(std::sync::Arc<tokio::sync::Notify>),
    /// The runner could not hand the prompt to its host, so no model ran.
    NeverRan,
}

impl Ends {
    pub(crate) fn restart(after: Vec<Self>) -> Self {
        Self::Restart {
            before: Box::new(Self::Spent("", 100)),
            after,
        }
    }

    fn transient(message: &str) -> Self {
        Self::Result(Box::new(
            RunResult::new("run", states::ERROR).with_error(RunError::new(
                "transient",
                message,
                "provider_error",
            )),
        ))
    }
}

/// A reader catalog as the tests give it: each tool with its capabilities,
/// or why the provider did not answer.
pub(crate) type Catalog = Result<Vec<(&'static str, &'static [&'static str])>, &'static str>;
type BeforeChildTemperature = Box<dyn Fn(&Child) + Send + Sync>;
type BeforeChildSend =
    for<'a> fn(&'a Child, &'a SendRequest) -> futures_util::future::BoxFuture<'a, ()>;
type CoreReply = Result<serde_json::Value, crate::client::CoreRefusal>;
type CoreHandler = Box<
    dyn Fn(&str, &serde_json::Value) -> futures_util::future::BoxFuture<'static, CoreReply>
        + Send
        + Sync,
>;
pub(crate) type LabCatalogs = BTreeMap<
    (&'static str, Option<&'static str>),
    Result<cortexkit_role_tool_provider::catalog::CatalogAnswer, &'static str>,
>;

type ToolReply = Result<Vec<u8>, cortexkit_role_compaction::wire::Refusal>;
type KeeperTool = for<'a> fn(
    &'a [u8],
    std::sync::Arc<crate::dreamer::tasks::keeper::tools::Attempt>,
    &'a crate::route::Route,
) -> futures_util::future::BoxFuture<'a, ToolReply>;
type LabTool = for<'a> fn(
    &'a [u8],
    std::sync::Arc<crate::dreamer::lab::Lab>,
) -> futures_util::future::BoxFuture<'a, ToolReply>;
type DecodeCatalog =
    fn(&[u8]) -> Result<cortexkit_role_tool_provider::catalog::CatalogAnswer, ClientError>;

fn lab_worker_project() -> Option<String> {
    crate::child_scopes::LAB_WORKER_SCOPE
        .try_with(|scope| scope.project().to_owned())
        .ok()
}

/// Routing offers `routes` in order, each on runner `rx` with harness `hx`
/// unless `no_harness` names it; an excluded route is skipped. `refuse`
/// answers every select with that refusal instead. The runner ends each run
/// with the next of `ends`, and declares `session_retention` with these
/// limits when `retention` is set.
pub struct Client {
    pub keeper_tool: Option<KeeperTool>,
    pub lab_tool: Option<LabTool>,
    pub decode_catalog: Option<DecodeCatalog>,
    pub(crate) routes: Vec<&'static str>,
    pub(crate) runner_identity: Option<(String, String)>,
    pub(crate) no_harness: Vec<&'static str>,
    pub(crate) refuse: Option<routing::RouteError>,
    pub(crate) retention: Option<SessionRetention>,
    pub(crate) ends: Mutex<VecDeque<Ends>>,
    pub selects: Mutex<Vec<SelectRequest>>,
    covered_router: bool,
    no_cost_echo: Option<&'static str>,
    covered_runners: Vec<&'static str>,
    pub reports: Mutex<Vec<String>>,
    report_ids: Mutex<Vec<Option<String>>>,
    report_inputs: Mutex<Vec<Option<u64>>>,
    pub sends: Mutex<Vec<(Child, SendRequest)>>,
    pub send_replies: Mutex<VecDeque<SendReply>>,
    pub send_errors: Mutex<VecDeque<ClientError>>,
    send_error_at: usize,
    run_reads: Mutex<Vec<String>>,
    pub(crate) tool_calls_available: bool,
    pub(crate) tool_calls_pending: bool,
    pub(crate) tool_calls_requests: Mutex<Vec<(Child, ToolCallsRequest)>>,
    pub(crate) tool_calls_pages: Mutex<VecDeque<Result<ToolCallsPage, ClientError>>>,
    pub status: Option<RunStatus>,
    pub cancels: Mutex<Vec<(String, String, tokio::time::Instant)>>,
    pub(crate) cancel_delay: Option<Duration>,
    withdrawals: Mutex<Vec<String>>,
    cache_policy: bool,
    pub(crate) route_script: Mutex<VecDeque<Result<&'static str, routing::RouteError>>>,
    /// The runners that take fetch plans.
    pub(crate) plans: Vec<&'static str>,
    /// The modules the daemon lists as tool providers, in the order it
    /// lists them.
    pub(crate) providers: Vec<&'static str>,
    /// Full catalog replies in order, repeating the last reply thereafter.
    pub(crate) provider_snapshots: Mutex<VecDeque<Vec<subc_client_rs::CatalogEntry>>>,
    pub(crate) provider_snapshot_reads: Mutex<Vec<tokio::time::Instant>>,
    /// Every listed provider's reader catalog, as (tool, capabilities), or
    /// why it isn't there, unless `catalogs` names the provider.
    pub(crate) catalog: Catalog,
    /// Reader catalogs of single providers, in place of `catalog`.
    pub(crate) catalogs: Vec<(&'static str, Catalog)>,
    /// Providers whose answer without a preset lists no `reader` preset.
    pub(crate) no_reader_preset: Vec<&'static str>,
    /// Providers whose description says they can confine their reader.
    pub(crate) confining: Vec<&'static str>,
    /// Providers that refuse to describe themselves.
    pub(crate) undescribed: Vec<&'static str>,
    /// Each provider asked to describe itself.
    pub(crate) described: Mutex<Vec<String>>,
    /// What the next reader requests are refused with, before `catalog`
    /// answers them.
    pub(crate) reader_refusals: Mutex<VecDeque<ClientError>>,
    /// The parameters of each reader request, refused ones included.
    pub(crate) reader_params: Mutex<Vec<serde_json::Value>>,
    /// Each catalog request: the provider and the preset it asked for.
    pub(crate) asked: Mutex<Vec<(String, Option<String>)>>,
    /// Overrides for a lab's exact provider/preset requests, including errors.
    pub(crate) lab_catalogs: Option<LabCatalogs>,
    pub(crate) lab_sidekick_answer: Option<Result<Vec<u8>, ClientError>>,
    pub(crate) lab_guidance_requests: Mutex<Vec<(String, String)>>,
    pub(crate) lab_sidekick_requests: Mutex<Vec<CatalogRequest>>,
    pub(crate) lab_guidance_missing: bool,
    pub(crate) lab_catalog_projects: Mutex<Vec<Option<String>>>,
    pub(crate) lab_send_projects: Mutex<Vec<Option<String>>>,
    pub(crate) lab_scopes: Option<std::sync::Arc<ChildScopes>>,
    /// What Entorhinal answers every call with; `None` for no answer.
    pub(crate) entorhinal: Option<serde_json::Value>,
    /// What it answers instead once a message was sent.
    pub(crate) entorhinal_after_send: Option<Option<serde_json::Value>>,
    /// Calling Entorhinal panics.
    pub(crate) entorhinal_panics: std::sync::atomic::AtomicBool,
    /// What core answers every call with; `None` for a core that is not
    /// installed.
    pub(crate) core: Option<CoreReply>,
    pub(crate) core_handler: Option<CoreHandler>,
    /// Each call to core: its method and params.
    pub(crate) core_calls: Mutex<Vec<(String, serde_json::Value)>>,
    pub(crate) lab: Option<std::sync::Arc<super::super::lab::Registry>>,
    pub(crate) lab_tool_results: Mutex<Vec<serde_json::Value>>,
    pub(crate) lab_result: Option<RunResult>,
    pub(crate) lab_verdicts_path: Option<std::path::PathBuf>,
    /// The most output tokens the selected model allows per reply, when a
    /// test needs one other than the default 32,000.
    pub(crate) max_output: Option<u64>,
    pub(crate) resolved_limits: Option<ResolvedLimits>,
    pub(crate) route_windows: BTreeMap<&'static str, u64>,
    pub(crate) lab_verdicts_after: Mutex<Vec<serde_json::Value>>,
    pub(crate) lab_select_delay: Option<Duration>,
    pub(crate) before_child_temperature: Option<BeforeChildTemperature>,
    pub(crate) before_child_result: Option<BeforeChildTemperature>,
    pub(crate) before_child_send: Option<BeforeChildSend>,
}

impl Client {
    pub fn with_transport(mut self, install: fn(&mut Self)) -> Self {
        install(&mut self);
        self
    }
}

impl Client {
    pub fn new(routes: &[&'static str], ends: &[Ends]) -> Self {
        Self {
            routes: routes.to_vec(),
            runner_identity: None,
            no_harness: Vec::new(),
            refuse: None,
            retention: None,
            ends: Mutex::new(ends.iter().cloned().collect()),
            selects: Mutex::default(),
            covered_router: false,
            no_cost_echo: None,
            covered_runners: Vec::new(),
            reports: Mutex::default(),
            report_ids: Mutex::default(),
            report_inputs: Mutex::default(),
            sends: Mutex::default(),
            send_replies: Mutex::default(),
            send_errors: Mutex::default(),
            send_error_at: 1,
            run_reads: Mutex::default(),
            tool_calls_available: false,
            tool_calls_pending: false,
            tool_calls_requests: Mutex::default(),
            tool_calls_pages: Mutex::default(),
            status: None,
            cancels: Mutex::default(),
            cancel_delay: None,
            withdrawals: Mutex::default(),
            cache_policy: false,
            route_script: Mutex::default(),
            plans: Vec::new(),
            providers: vec!["aft"],
            provider_snapshots: Mutex::default(),
            provider_snapshot_reads: Mutex::default(),
            catalog: Err("no reader in this test"),
            catalogs: Vec::new(),
            no_reader_preset: Vec::new(),
            confining: Vec::new(),
            undescribed: Vec::new(),
            described: Mutex::default(),
            reader_refusals: Mutex::default(),
            reader_params: Mutex::default(),
            asked: Mutex::default(),
            lab_catalogs: None,
            keeper_tool: None,
            lab_tool: None,
            decode_catalog: None,
            lab_sidekick_answer: None,
            lab_guidance_requests: Mutex::default(),
            lab_sidekick_requests: Mutex::default(),
            lab_guidance_missing: false,
            lab_catalog_projects: Mutex::default(),
            lab_send_projects: Mutex::default(),
            lab_scopes: None,
            entorhinal: None,
            entorhinal_after_send: None,
            entorhinal_panics: Default::default(),
            core: None,
            core_handler: None,
            core_calls: Mutex::default(),
            lab: None,
            lab_tool_results: Mutex::default(),
            lab_result: None,
            lab_verdicts_path: None,
            max_output: None,
            resolved_limits: None,
            route_windows: BTreeMap::new(),
            lab_verdicts_after: Mutex::default(),
            lab_select_delay: None,
            before_child_temperature: None,
            before_child_result: None,
            before_child_send: None,
        }
    }

    pub fn children(&self) -> Vec<String> {
        let sends = self.sends.lock().unwrap();
        sends
            .iter()
            .map(|(child, _)| without_start(&child.session.session))
            .collect()
    }
}

/// A child's name without the start time of its run, which is the clock's.
pub(crate) fn without_start(child: &str) -> String {
    let Some((run, rest)) = child.split_once('.') else {
        return child.to_owned();
    };
    let run = run.rsplit_once('-').filter(|(run, started)| {
        run.ends_with(|last: char| last.is_ascii_digit())
            && i64::from_str_radix(started, 16).is_ok()
    });
    run.map_or_else(|| child.to_owned(), |(run, _)| format!("{run}.{rest}"))
}

impl RunnerClient for Client {
    async fn decision_accounts_only(&self, session: &SessionRef) -> Option<bool> {
        Some(self.covered_runners.contains(&session.runner.as_str()))
    }

    async fn child_on_spend_limit(&self, child: &Child) -> bool {
        self.decision_accounts_only(&child.session).await == Some(true)
    }

    async fn child_cache_policy(&self, _: &Child) -> bool {
        self.cache_policy
    }

    async fn child_temperature(&self, child: &Child) -> bool {
        if let Some(before) = &self.before_child_temperature {
            before(child);
        }
        false
    }
    async fn child_tool_calls_available(&self, _: &Child) -> bool {
        self.tool_calls_available
    }

    async fn child_tool_calls(
        &self,
        child: &Child,
        request: ToolCallsRequest,
    ) -> Result<ToolCallsPage, ClientError> {
        self.tool_calls_requests
            .lock()
            .unwrap()
            .push((child.clone(), request));
        if self.tool_calls_pending {
            std::future::pending::<()>().await;
        }
        self.tool_calls_pages
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted page")
    }
    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        _: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        let panics = self
            .entorhinal_panics
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(!panics, "the name of a project");
        let reply = match &self.entorhinal_after_send {
            Some(later) if !self.sends.lock().unwrap().is_empty() => later.as_ref()?,
            _ => self.entorhinal.as_ref()?,
        };
        Some(Ok(serde_json::to_vec(reply).expect("a JSON reply")))
    }
    async fn core_call(
        &self,
        method: &str,
        params: serde_json::Value,
        _: std::time::Duration,
    ) -> Result<serde_json::Value, crate::client::CoreRefusal> {
        let reply = self
            .core_handler
            .as_ref()
            .map(|handle| handle(method, &params));
        self.core_calls
            .lock()
            .unwrap()
            .push((method.to_owned(), params));
        if let Some(reply) = reply {
            return reply.await;
        }
        self.core
            .clone()
            .unwrap_or_else(|| Err(crate::client::CoreRefusal::not_installed()))
    }
    async fn child_plans(&self, child: &Child) -> bool {
        if let Some(scopes) = &self.lab_scopes {
            if scopes
                .for_child(child.project_root.as_deref().unwrap())
                .await
                .is_err()
            {
                return false;
            }
        }
        self.plans.contains(&child.session.runner.as_str())
    }
    async fn end_worker_scope(&self, scope: &WorkerScope) -> Result<(), ClientError> {
        if let Some(scopes) = &self.lab_scopes {
            scopes
                .end_worker_scope(scope)
                .await
                .map_err(|error| ClientError::new(error.to_string()))?;
        }
        Ok(())
    }
    async fn tool_providers(&self) -> Result<Vec<String>, ClientError> {
        Ok(self.providers.iter().map(|id| (*id).to_owned()).collect())
    }
    async fn tool_provider_catalog(
        &self,
    ) -> Result<Vec<subc_client_rs::CatalogEntry>, ClientError> {
        self.provider_snapshot_reads
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        let mut snapshots = self.provider_snapshots.lock().unwrap();
        Ok(if snapshots.len() > 1 {
            snapshots.pop_front().unwrap()
        } else {
            snapshots.front().cloned().unwrap_or_default()
        })
    }
    async fn provider_describe(
        &self,
        _: &Child,
        provider: &str,
    ) -> Result<RoleDescribe, ClientError> {
        self.described.lock().unwrap().push(provider.to_owned());
        if self.undescribed.contains(&provider) {
            return Err(ClientError::new("role.describe: no answer"));
        }
        let capabilities = if self.confining.contains(&provider) {
            vec!["tool-catalog-confine-reader/v1".into()]
        } else {
            vec!["tool-views/v1".into()]
        };
        Ok(RoleDescribe::new(Vec::new(), "test").with_capabilities(capabilities))
    }
    async fn tool_catalog(
        &self,
        child: &Child,
        provider: &str,
        request: &CatalogRequest,
    ) -> Result<cortexkit_role_tool_provider::catalog::CatalogAnswer, ClientError> {
        let preset = request.preset.as_deref();
        if let Some(scopes) = &self.lab_scopes {
            scopes
                .for_child(child.project_root.as_deref().unwrap())
                .await
                .map_err(|error| ClientError::new(error.to_string()))?;
        }
        self.asked
            .lock()
            .unwrap()
            .push((provider.to_owned(), preset.map(str::to_owned)));
        if preset == Some("reader") {
            self.reader_params
                .lock()
                .unwrap()
                .push(json!(request.params));
            if let Some(refusal) = self.reader_refusals.lock().unwrap().pop_front() {
                return Err(refusal);
            }
        }
        if let Some(catalogs) = &self.lab_catalogs {
            self.lab_catalog_projects
                .lock()
                .unwrap()
                .push(lab_worker_project());
            if let Some(answer) = catalogs.get(&(provider, preset)) {
                return answer.clone().map_err(ClientError::new);
            }
        }
        let tools = self
            .catalogs
            .iter()
            .find(|(named, _)| *named == provider)
            .map_or_else(|| self.catalog.clone(), |(_, catalog)| catalog.clone())
            .map_err(ClientError::new)?;
        let mut answer = cortexkit_role_tool_provider::catalog::CatalogAnswer::default();
        // Only an answer to a request without a preset lists the presets.
        if preset.is_none() {
            answer.presets = if self.no_reader_preset.contains(&provider) {
                vec!["worker".into()]
            } else {
                vec!["reader".into(), "worker".into()]
            };
        }
        answer.tools = tools
            .into_iter()
            .map(|(name, capabilities)| {
                let mut tool = cortexkit_role_tool_provider::catalog::CatalogTool::default();
                tool.name = name.into();
                tool.capabilities = capabilities.iter().map(|tag| (*tag).to_owned()).collect();
                tool
            })
            .collect();
        Ok(answer)
    }
    async fn lab_tool_catalog(
        &self,
        child: &Child,
        provider: &str,
        request: &CatalogRequest,
    ) -> Result<cortexkit_role_tool_provider::catalog::CatalogAnswer, ClientError> {
        use cortexkit_role_tool_provider::catalog::{system_text_digest, SystemTextAnswer};

        let preset = request.preset.as_deref().expect("lab catalog preset");
        if provider == "prefrontal" {
            self.lab_sidekick_requests
                .lock()
                .unwrap()
                .push(request.clone());
        }
        self.lab_guidance_requests
            .lock()
            .unwrap()
            .push((provider.to_owned(), preset.to_owned()));
        let mut answer = self.tool_catalog(child, provider, request).await?;
        if provider == "prefrontal" {
            match &self.lab_sidekick_answer {
                Some(Ok(bytes)) => {
                    return self
                        .decode_catalog
                        .expect("scripted runner needs a catalog decode hook")(
                        bytes
                    );
                }
                Some(Err(error)) if request.params.contains_key("default_root") => {
                    return Err(error.clone());
                }
                _ => {}
            }
        }
        if answer.system_text.is_none() && !self.lab_guidance_missing {
            let text = "Reader guidance from the fixture.";
            answer.system_text = Some(
                SystemTextAnswer::new(system_text_digest(text), "a".repeat(64))
                    .with_text(text)
                    .with_tool_names(answer.tools.iter().map(|t| &t.name)),
            );
        }
        Ok(answer)
    }
    async fn child_session_retention(&self, _: &Child) -> Option<SessionRetention> {
        self.retention
    }
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        unreachable!()
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!()
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!()
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        if let Some(hook) = self.before_child_send {
            hook(child, &request).await;
        }
        if self.lab_catalogs.is_some() {
            self.lab_send_projects
                .lock()
                .unwrap()
                .push(lab_worker_project());
        }
        let send_number = {
            let mut sends = self.sends.lock().unwrap();
            sends.push((child.clone(), request));
            sends.len()
        };
        if send_number >= self.send_error_at {
            if let Some(error) = self.send_errors.lock().unwrap().pop_front() {
                return Err(error);
            }
        }
        if let Some(reply) = self.send_replies.lock().unwrap().pop_front() {
            return Ok(reply);
        }
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some("run".into());
        Ok(reply)
    }
    async fn child_result(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        if let Some(hook) = &self.before_child_result {
            hook(child);
        }
        self.run_reads.lock().unwrap().push(request.run_id);
        let ends = self
            .ends
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted run end");
        let ends = if let Ends::KeeperTools(calls, then) = ends {
            let route = crate::route::Route {
                session: child.session.clone(),
                workdir: child.project_root.clone(),
                project: None,
                paying_agent: None,
                chat_scope: None,
                agent_id: None,
            };
            let keeper =
                crate::dreamer::tasks::keeper::tools::current(&route).expect("active keeper child");
            for call in calls {
                let bytes = serde_json::to_vec(&call).unwrap();
                let reply = if matches!(call["name"].as_str(), Some("read" | "search")) {
                    let sends = self.sends.lock().unwrap();
                    let send = &sends.last().unwrap().1;
                    assert!(send.plan.as_ref().unwrap()["tool_items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|item| item["provider"] == "aft" && item["preset"] == "reader"));
                    let root = std::path::Path::new(child.project_root.as_deref().unwrap());
                    let args = &call["arguments"];
                    let path = args["path"].as_str().unwrap();
                    let text = std::fs::read_to_string(root.join(path)).unwrap();
                    let text = if let Some(query) = args["query"].as_str() {
                        if text.contains(query) {
                            format!("{path}: {text}")
                        } else {
                            String::new()
                        }
                    } else {
                        text
                    };
                    serde_json::to_vec(&json!({"content":[{"type":"text","text":text}]})).unwrap()
                } else {
                    self.keeper_tool
                        .expect("scripted runner needs a keeper tool hook")(
                        &bytes,
                        keeper.clone(),
                        &route,
                    )
                    .await
                    .unwrap()
                };
                self.lab_tool_results
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&reply).unwrap());
            }
            *then
        } else {
            ends
        };
        let (ends, restart) = match ends {
            Ends::Restart { before, after } => (*before, Some(after)),
            ends => (ends, None),
        };
        let result = match ends {
            Ends::KeeperTools(..) => unreachable!("nested keeper tool script"),
            Ends::Restart { .. } => unreachable!("nested restart"),
            Ends::Active => RunResult::new("run", states::ACTIVE),
            Ends::NoResult => std::future::pending().await,
            Ends::Panics => panic!("the words of a memory"),
            Ends::HeldResult(entered) => {
                entered.notify_one();
                std::future::pending().await
            }
            Ends::Result(result) => *result,
            Ends::Reply(text) => completed(text, None),
            Ends::DelayedReply(delay) => {
                tokio::time::sleep(delay).await;
                completed("review finished", None)
            }
            Ends::Spent(text, tokens) => {
                let mut result = completed(text, None);
                let mut usage = cortexkit_role_llm_runner::usage::RunUsage::default();
                usage.steps = 1;
                usage.input_tokens = Some(tokens);
                result.usage = Some(usage);
                result
            }
            Ends::Capped => completed("{\"partial\":", Some(Finish::Length)),
            Ends::StepCapped(steps) => {
                let mut result = RunResult::new("run", states::MAX_STEPS);
                let mut usage = cortexkit_role_llm_runner::usage::RunUsage::default();
                usage.steps = steps;
                usage.input_tokens = Some(1_000);
                result.usage = Some(usage);
                result
            }
            Ends::LabTools(calls) => {
                let route = crate::route::Route {
                    session: child.session.clone(),
                    workdir: child.project_root.clone(),
                    project: None,
                    paying_agent: None,
                    chat_scope: None,
                    agent_id: None,
                };
                let lab = self
                    .lab
                    .as_ref()
                    .unwrap()
                    .get(&route)
                    .expect("active lab child");
                let mut result = completed("", Some(Finish::Stop));
                let mut usage = cortexkit_role_llm_runner::usage::RunUsage::default();
                usage.steps = calls.len() as u64 + 1;
                usage.input_tokens = Some(123);
                usage.cache_write_tokens = Some(17);
                usage.cached_input_tokens = Some(321);
                usage.output_tokens = Some(42);
                result.usage = Some(usage);
                for call in calls {
                    let bytes = serde_json::to_vec(&call).unwrap();
                    let reply = self
                        .lab_tool
                        .expect("scripted runner needs a lab tool hook")(
                        &bytes, lab.clone()
                    )
                    .await
                    .unwrap();
                    self.lab_tool_results
                        .lock()
                        .unwrap()
                        .push(serde_json::from_slice(&reply).unwrap());
                    if let Some(path) = &self.lab_verdicts_path {
                        let bytes = std::fs::read(path).unwrap();
                        self.lab_verdicts_after
                            .lock()
                            .unwrap()
                            .push(serde_json::from_slice(&bytes).unwrap());
                    }
                }
                self.lab_result.clone().unwrap_or(result)
            }
            Ends::NeverRan => crate::summary::run::never_ran_tests::handover("nothing_written"),
            Ends::Error(message) => {
                let mut result = RunResult::new("run", states::ERROR);
                result.error = Some(RunError::new("provider", message, "provider_error"));
                result
            }
            Ends::Full(reset) | Ends::SpentFull(reset, _) => {
                let error = RunError::new(
                    "transient",
                    "every account on the route is at its concurrency cap",
                    cortexkit_role_llm_runner::errors::CONCURRENCY_FULL,
                )
                .with_resets_at_ms(reset);
                let mut result = RunResult::new("run", states::ERROR);
                result.awaits = Some(cortexkit_role_llm_runner::errors::ending_awaits(
                    &error,
                    now_ms() as u64,
                ));
                result.error = Some(error);
                if let Ends::SpentFull(_, tokens) = ends {
                    let mut usage = cortexkit_role_llm_runner::usage::RunUsage::default();
                    usage.steps = 1;
                    usage.input_tokens = Some(tokens);
                    result.usage = Some(usage);
                }
                result
            }
        };
        let Some(after) = restart else {
            return Ok(result);
        };
        let sends = self.sends.lock().unwrap();
        let request = serde_json::to_value(&sends.last().unwrap().1).unwrap();
        let mut ends = self.ends.lock().unwrap();
        if request["on_restart"] == "resume" {
            let mut paused = RunResult::new("run", states::PAUSED);
            paused.reason = Some(RunReason::Restart.into());
            paused.usage.clone_from(&result.usage);
            for end in after.into_iter().rev() {
                ends.push_front(end);
            }
            ends.push_front(Ends::Result(Box::new(paused)));
        } else {
            let mut interrupted = RunResult::new("run", states::INTERRUPTED);
            interrupted.reason =
                Some(cortexkit_role_llm_runner::run::interrupt_reasons::RUNNER_SHUTDOWN.into());
            ends.push_front(Ends::Result(Box::new(interrupted)));
        }
        let mut active = RunResult::new("run", states::ACTIVE);
        active.usage = result.usage;
        Ok(active)
    }

    async fn child_status(&self, _: &Child, _: RunStatusRequest) -> Result<RunStatus, ClientError> {
        self.status
            .clone()
            .ok_or_else(|| ClientError::new("run.status unavailable"))
    }

    async fn cancel_child_run(&self, child: &Child, run_id: &str) -> Result<bool, ClientError> {
        if let Some(delay) = self.cancel_delay {
            tokio::time::sleep(delay).await;
        }
        if self.status.is_none() {
            return Ok(false);
        }
        self.cancels.lock().unwrap().push((
            child.session.session.clone(),
            run_id.to_owned(),
            tokio::time::Instant::now(),
        ));
        Ok(true)
    }

    async fn retract_child_send(
        &self,
        _: &Child,
        id: &str,
    ) -> Result<crate::client::ChildRetract, ClientError> {
        self.withdrawals.lock().unwrap().push(id.to_owned());
        Ok(crate::client::ChildRetract::NotPending)
    }
}

pub(crate) fn completed(text: &str, finish: Option<Finish>) -> RunResult {
    let mut result = RunResult::new("run", states::COMPLETED);
    result.finish = finish;
    result.final_message = Some(FinalMessage {
        ordinal: 1,
        mid: "answer".into(),
        text: text.into(),
    });
    result
}

impl Router for Client {
    async fn cost_nothing_extra(&self) -> Option<bool> {
        Some(self.covered_router)
    }

    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        self.selects.lock().unwrap().push(request.clone());
        if let Some(delay) = self.lab_select_delay {
            tokio::time::sleep(delay).await;
        }
        if let Some(refusal) = &self.refuse {
            return Err(refusal.clone());
        }
        let excluded = request.exclude.unwrap_or_default();
        let scripted = self.route_script.lock().unwrap().pop_front().transpose()?;
        let Some(route) = scripted.as_ref().or_else(|| {
            self.routes
                .iter()
                .find(|route| !excluded.iter().any(|x| x == *route))
        }) else {
            return Err(routing::RouteError {
                code: "no_route".into(),
                message: "every route excluded".into(),
                detail: None,
            });
        };
        let (provider, model) = route.split_once('/').unwrap();
        let reference = RouteRef::new(provider, model);
        let mut runner = RunnerRef::new(format!("r{model}"), reference.clone());
        if !self.no_harness.contains(route) {
            runner.harness = Some(format!("h{model}"));
        }
        if let Some((module, harness)) = &self.runner_identity {
            runner.module.clone_from(module);
            runner.harness = Some(harness.clone());
        }
        let mut answer = SelectAnswer::new(
            format!("decision-{model}"),
            reference,
            runner,
            self.route_windows.get(route).copied().unwrap_or(200_000),
            self.max_output.unwrap_or(32_000),
            u64::MAX,
            "test",
        );
        if request.cost.is_some() && self.covered_router && self.no_cost_echo != Some(*route) {
            answer = answer.with_cost(routing::NOTHING_EXTRA);
        }
        Ok(match &self.resolved_limits {
            Some(limits) => answer.with_limits(limits.clone()),
            None => answer,
        })
    }
    async fn report(&self, request: ReportRequest) {
        let outcome = serde_json::to_value(&request.outcome).unwrap();
        self.report_inputs
            .lock()
            .unwrap()
            .push(request.usage.as_ref().and_then(|usage| usage.input_tokens));
        self.report_ids
            .lock()
            .unwrap()
            .push(request.usage.and_then(|usage| usage.run_id));
        self.reports.lock().unwrap().push(format!(
            "{} {}",
            request.decision_id,
            outcome.as_str().unwrap()
        ));
    }
}

pub(crate) fn long_account_limit() -> ClientError {
    let mut error = ClientError::refused("account_limit_exhausted", "account exhausted");
    error.detail = Some(json!({"retry_after_s": 3 * 3600}));
    error
}

#[tokio::test(start_paused = true)]
async fn account_reroute_dreamer_selects_again_immediately() {
    let client = Client::new(&[], &[Ends::Reply("ok")]);
    client
        .route_script
        .lock()
        .unwrap()
        .extend([Ok("p/a"), Ok("p/b")]);
    client
        .send_errors
        .lock()
        .unwrap()
        .push_back(long_account_limit());
    let start = tokio::time::Instant::now();
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.model.model, "b");
    assert_eq!(start.elapsed(), Duration::ZERO);
    let requests = client.selects.lock().unwrap();
    assert_eq!(
        requests.as_slice(),
        [requests[0].clone(), requests[0].clone()]
    );
    assert_eq!(
        *client.reports.lock().unwrap(),
        ["decision-a cancelled", "decision-b completed"]
    );
}

/// A task whose input always fits, unless `fits` is false, and which
/// accepts only the reply `"ok"`.
pub struct Task {
    pub fits: bool,
}

impl TaskInput for Task {
    fn system(&self) -> &str {
        "You classify memories."
    }
    fn prompt(&self, window: Window, output_tokens: u64) -> Option<String> {
        self.fits
            .then(|| format!("{} {output_tokens}", window.context_window))
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        if reply == "ok" {
            Ok(())
        } else {
            Err(format!("not ok: {reply}"))
        }
    }
}

fn classify() -> &'static DreamDemand {
    DREAM_DEMANDS
        .iter()
        .find(|demand| demand.kind == "classify-memories")
        .unwrap()
}

pub fn job() -> TaskRun<'static> {
    TaskRun {
        demand: classify(),
        run_id: "17",
        project_root: "/work/project",
        reader: None,
        remaining_tokens: u64::MAX,
        attribution: None,
    }
}

#[tokio::test]
async fn an_own_app_tool_task_waits_for_setup_without_even_selecting_a_model() {
    use mc_ports::own_app::{test_support::Owner, OwnApp, Target};
    use std::sync::Arc;

    let owner = Arc::new(Owner::new(|method, _| {
        panic!("a tool task called the app owner: {method}")
    }));
    let profile = Target::Chat(cortexkit_role_compaction::read::SessionRef::new(
        "thalamus-harness",
        "pi",
        "nightly-fixture",
    ));
    let demand = DREAM_DEMANDS
        .iter()
        .find(|demand| demand.kind == "verify")
        .unwrap();
    let client = OwnApp::new(owner.clone(), profile, routing::dream_consumer(demand.kind));
    let result = run(&client, &TaskRun { demand, ..job() }, &Task { fits: true }).await;
    let Err(TaskError::AccountWait { wait, .. }) = result else {
        panic!("a task with tools should not run in the app: {result:?}");
    };
    assert_eq!(wait.code, "tools_unsupported");
    assert_eq!(wait.own_app_setup(), Some("pi"));
    assert!(owner.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn broca_drain_send_classify_follows_finished_retry_on_the_original_send() {
    use cortexkit_role_llm_runner::wire::read_reply;

    let run_id = "run-sid-FTMmeqKCA4DB1j0WZLKFA4";
    let mut result = completed("ok", Some(Finish::Stop));
    result.run_id = run_id.into();
    let mut client = Client::new(&["p/a"], &[Ends::Result(Box::new(result))]);
    client.cache_policy = true;
    client.status = Some(RunStatus::new(states::COMPLETED));
    let recordings: [&[u8]; 3] = [
        include_bytes!("../../../mc-module/testdata/drain-planless-cache-v1/first-send.json"),
        include_bytes!("../../../mc-module/testdata/drain-planless-cache-v1/retry.json"),
        include_bytes!("../../../mc-module/testdata/drain-planless-cache-v1/send-status.json"),
    ];
    client
        .send_replies
        .lock()
        .unwrap()
        .extend(recordings.map(|body| read_reply::<SendReply>(body).unwrap()));

    let start = tokio::time::Instant::now();
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.text, "ok");
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(client.children(), ["mc-dream:17:0.0"; 3]);
    let sends = client.sends.lock().unwrap();
    let original = serde_json::to_vec(&sends[0].1).unwrap();
    assert_eq!(sends[0].1.send_id, "mc-dream:17:0.0");
    assert!(sends[0].1.cache.is_some() && sends[0].1.plan.is_none());
    assert!(sends
        .iter()
        .all(|(_, request)| serde_json::to_vec(request).unwrap() == original));
    assert_eq!(*client.run_reads.lock().unwrap(), [run_id]);
    assert_eq!(*client.reports.lock().unwrap(), ["decision-a completed"]);
    assert!(client.cancels.lock().unwrap().is_empty());
    assert!(client.withdrawals.lock().unwrap().is_empty());
}

pub async fn ordinary_dreamer_catalog_is_silent(
    workdir: &std::path::Path,
    fetch_ordinary_catalog: BeforeChildSend,
    install: fn(&mut Client),
) {
    let job = TaskRun {
        run_id: "ordinary-catalog",
        project_root: workdir.to_str().unwrap(),
        ..verify()
    };
    let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]).with_transport(install);
    client.runner_identity = Some(("broca".into(), "broca".into()));
    client.plans = vec!["broca"];
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    client.before_child_send = Some(fetch_ordinary_catalog);
    run(&client, &job, &Task { fits: true }).await.unwrap();
    assert_eq!(client.children(), ["mc-dream:ordinary-catalog:0.0"]);
}

#[tokio::test(start_paused = true)]
async fn interrupted_run_reason_reaches_the_nightly_task_error() {
    for reason in [Some("runner_shutdown"), None] {
        let mut answer = json!({"run_id": "run", "state": "interrupted"});
        if let Some(reason) = reason {
            answer["reason"] = json!(reason);
        }
        let result = serde_json::from_value(answer).unwrap();
        let client = Client::new(&["p/a"], &[Ends::Result(Box::new(result))]);
        let task = Task { fits: true };
        let job = job();
        let (result, log) = crate::test_log::logged_async(run(&client, &job, &task)).await;
        let expected = reason.unwrap_or("no reason given");
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("the run ended interrupted: {expected} (child mc-dream:17:0.0)")
        );
        assert!(
            log.lines()
                .any(|line| line.contains("a child run ended without completing")
                    && line.contains(expected)),
            "{log}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn run_reason_does_not_change_nightly_retry_or_request_refusal() {
    for reason in [
        None,
        Some("timeout"),
        Some("rate_limit_429"),
        Some("runner_shutdown"),
        Some("invalid_request_error: prompt refused"),
    ] {
        let mut result = RunResult::new("run", states::ERROR);
        result.reason = reason.map(str::to_owned);
        let client = Client::new(&["p/a"], &[Ends::Result(Box::new(result))]);
        let error = run(&client, &job(), &Task { fits: true })
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                TaskError::Failed {
                    request_specific: false,
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(client.children().len(), 1);
        assert_eq!(
            error.to_string(),
            format!(
                "the run ended error: {} (child mc-dream:17:0.0)",
                reason.unwrap_or("no reason given")
            )
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_run_sends_the_task_to_a_child_of_its_own_where_routing_chose() {
    let client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.text, "ok");
    assert_eq!(reply.runner, "ra");
    assert_eq!(reply.child, "mc-dream:17:0.0");
    // The task kind's own consumer, at its demand, on no particular runner.
    let selects = client.selects.lock().unwrap();
    assert_eq!(selects[0].consumer, "magic-context.dream.classify-memories");
    assert_eq!(selects[0].runners, None);
    drop(selects);
    let sends = client.sends.lock().unwrap();
    let (child, request) = &sends[0];
    assert_eq!(child.session.runner, "ra");
    assert_eq!(child.session.harness, "ha");
    assert_eq!(child.project_root.as_deref(), Some("/work/project"));
    // The prompt is built for the chosen model's window and output.
    assert_eq!(request.prompt.as_deref(), Some("200000 32000"));
    assert_eq!(
        request.runner_params["system"],
        json!("You classify memories.")
    );
    assert_eq!(request.runner_params["tools"], json!([]));
    assert_eq!(request.runner_params["stop_when"], json!({"max_steps": 1}));
    assert!(request.plan.is_none());
    assert_eq!(request.route_decision_id.as_deref(), Some("decision-a"));
    drop(sends);
    assert_eq!(*client.reports.lock().unwrap(), ["decision-a completed"]);
}

#[tokio::test(start_paused = true)]
async fn audit_fallback_usage_reaches_the_dreamer_budget() {
    let client = Client::new(
        &["p/a", "p/b"],
        &[Ends::Spent("nonsense", 70_000), Ends::Spent("ok", 30_000)],
    );
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(client.children().len(), 2);
    assert_eq!(reply.usage.unwrap().prompt_tokens, Some(100_000));
}

#[tokio::test(start_paused = true)]
async fn an_unusable_or_cut_off_reply_moves_to_the_next_model() {
    let client = Client::new(
        &["p/a", "p/b", "p/c"],
        &[Ends::Reply("nonsense"), Ends::Capped, Ends::Reply("ok")],
    );
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.runner, "rc");
    assert_eq!(
        client.children(),
        ["mc-dream:17:0.0", "mc-dream:17:1.0", "mc-dream:17:2.0"]
    );
    let selects = client.selects.lock().unwrap();
    assert_eq!(
        selects[2].exclude,
        Some(vec!["p/a".to_owned(), "p/b".to_owned()])
    );
    drop(selects);
    assert_eq!(
        *client.reports.lock().unwrap(),
        [
            "decision-a failed",
            "decision-b failed",
            "decision-c completed"
        ]
    );
}

/// Each child a dreamer run creates, one per model it tries, is attributed
/// to the task and its project, with no head session or agent behind it.
#[tokio::test(start_paused = true)]
async fn every_dreamer_child_is_attributed_to_its_task_and_project() {
    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let purpose = crate::attribution::Purpose::dream("classify-memories", Some("pj-dream"));
    let mut job = job();
    job.attribution = Some(crate::attribution::Attribution {
        db: &db,
        purpose: &purpose,
        deletion_fence: None,
    });
    let client = Client::new(
        &["p/a", "p/b"],
        &[Ends::Reply("nonsense"), Ends::Reply("ok")],
    );
    run(&client, &job, &Task { fits: true }).await.unwrap();
    assert!(client
        .sends
        .lock()
        .unwrap()
        .iter()
        .all(|(child, _)| { child.payer == crate::client::Payer::Project("pj-dream".into()) }));
    let facts: Vec<serde_json::Value> = crate::attribution::test_support::rows(&db)
        .into_iter()
        .map(|(_, body, _)| serde_json::from_str(&body).unwrap())
        .collect();
    assert_eq!(facts.len(), 2);
    for (fact, (runner, harness, child)) in facts.iter().zip([
        ("ra", "ha", "mc-dream:17:0.0"),
        ("rb", "hb", "mc-dream:17:1.0"),
    ]) {
        assert_eq!(
            fact["subject"],
            json!({"kind": "session", "runner": runner, "harness": harness, "session": child})
        );
        assert_eq!(fact["workload"], "dreamer");
        assert_eq!(fact["task"], "magic-context.dream.classify-memories");
        assert_eq!(fact["project_id"], "pj-dream");
        assert_eq!(fact["parent"], serde_json::Value::Null);
        assert_eq!(fact["alfonso"], serde_json::Value::Null);
    }
}

#[tokio::test(start_paused = true)]
async fn workspace_task_has_no_named_payer_even_in_a_project_folder() {
    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let purpose = crate::attribution::Purpose::dream("classify-memories", None);
    let mut job = job();
    job.attribution = Some(crate::attribution::Attribution {
        db: &db,
        purpose: &purpose,
        deletion_fence: None,
    });
    let client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    run(&client, &job, &Task { fits: true }).await.unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0.project_root.as_deref(), Some(job.project_root));
    assert_eq!(sends[0].0.payer, crate::client::Payer::Unnamed);
}

#[tokio::test(start_paused = true)]
async fn three_failed_models_fail_the_run_with_the_last_reason() {
    let client = Client::new(
        &["p/a", "p/b", "p/c", "p/d"],
        &[Ends::Reply("x"), Ends::Reply("y"), Ends::Reply("z")],
    );
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    assert!(
        matches!(&error, TaskError::Failed { error, unusable_reply: true, .. } if error.contains("not ok: z") && error.contains("mc-dream:17:2.0")),
        "{error:?}"
    );
    assert_eq!(client.selects.lock().unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_waiting_fallback_preserves_the_failed_dreamer_route() {
    for wait in [Ends::NeverRan, Ends::Full((now_ms() + 120_000) as u64)] {
        let client = Client::new(&["p/a", "p/b"], &[Ends::Reply("bad first reply"), wait]);
        let error = run(&client, &job(), &Task { fits: true })
            .await
            .unwrap_err();
        assert!(
            matches!(&error, TaskError::Failed { error, unusable_reply: true, .. } if error.contains("bad first reply")),
            "{error:?}"
        );
        assert_eq!(
            *client.reports.lock().unwrap(),
            ["decision-a failed", "decision-b cancelled"]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_hold_of_all_models_makes_a_nightly_fallback_wait_after_a_paid_failure() {
    for refusal in [
        crate::summary::run::catalog_withdrawn_tests::refusal(0),
        ClientError::refused(cortexkit_role_budget::SPEND_CHECK_UNAVAILABLE, "away"),
    ] {
        let code = refusal.code.clone().unwrap();
        let mut client = Client::new(
            &["p/a", "p/b", "p/c"],
            &[Ends::Spent("bad first reply", 8_000)],
        );
        client.send_error_at = 2;
        client.send_errors.lock().unwrap().push_back(refusal);
        let error = run(&client, &job(), &Task { fits: true })
            .await
            .unwrap_err();
        let TaskError::AccountWait {
            wait,
            usage: Some(usage),
            pre_admission_no_model: false,
            prior_failure: None,
        } = error
        else {
            panic!("expected a nightly wait carrying the first route's usage, got {error:?}");
        };
        assert_eq!(wait.code, code);
        assert_eq!(wait.until_ms - wait.at_ms, 60_000);
        assert_eq!(usage.prompt_tokens, Some(8_000));
        assert_eq!(client.children(), ["mc-dream:17:0.0", "mc-dream:17:1.0"]);
        assert_eq!(client.selects.lock().unwrap().len(), 2);
        assert_eq!(
            *client.reports.lock().unwrap(),
            ["decision-a failed", "decision-b cancelled"]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_transient_error_retries_on_the_same_model_in_a_new_child() {
    let client = Client::new(
        &["p/a"],
        &[Ends::transient("overloaded"), Ends::Reply("ok")],
    );
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.child, "mc-dream:17:0.1");
    assert_eq!(client.children(), ["mc-dream:17:0.0", "mc-dream:17:0.1"]);
    assert_eq!(*client.reports.lock().unwrap(), ["decision-a completed"]);
}

#[tokio::test(start_paused = true)]
async fn a_model_without_a_harness_or_room_for_the_input_is_passed_over_unsent() {
    let mut client = Client::new(&["p/a", "p/b"], &[Ends::Reply("ok")]);
    client.no_harness = vec!["p/a"];
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.runner, "rb");
    assert_eq!(
        *client.reports.lock().unwrap(),
        ["decision-a cancelled", "decision-b completed"]
    );

    let client = Client::new(&["p/a", "p/b", "p/c"], &[]);
    let error = run(&client, &job(), &Task { fits: false })
        .await
        .unwrap_err();
    assert!(
        matches!(&error, TaskError::Failed { error, unusable_reply: false, request_specific: true, .. } if error.contains("doesn't fit")),
        "{error:?}"
    );
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(client.reports.lock().unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_routing_refusal_with_a_reset_time_is_a_wait_not_a_failure() {
    let mut client = Client::new(&["p/a"], &[]);
    client.refuse = Some(routing::RouteError {
        code: "no_route".into(),
        message: "every account is out".into(),
        detail: Some(json!({"reason": "quota_or_cooldown", "reset_at_ms": 4_000_000_000_000u64})),
    });
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    assert!(
        matches!(&error, TaskError::AccountWait { wait, .. } if wait.send == SendKind::Dream),
        "{error:?}"
    );
    assert!(client.sends.lock().unwrap().is_empty());
}

/// Routing's refusal when every model slot is taken, with its reset when
/// given.
#[cfg(test)]
fn capacity_full(reset: Option<i64>) -> routing::RouteError {
    let mut detail = json!({"reason": "concurrency_full"});
    if let Some(reset) = reset {
        detail["reset_at_ms"] = json!(reset);
    }
    routing::RouteError {
        code: "no_route".into(),
        message: "every account on every adequate route is at its cap".into(),
        detail: Some(detail),
    }
}

/// Routing's full capacity ends the run as a wait, until routing's reset or
/// for the default five minutes when the refusal names none: no child
/// starts, and nothing counts against the task or a route.
#[tokio::test(start_paused = true)]
async fn a_full_capacity_refusal_is_a_wait_until_routing_s_reset() {
    use crate::summary::account_wait::DEFAULT_WAIT_MS;
    for reset in [Some(now_ms() + 10 * 60_000), None] {
        let mut client = Client::new(&["p/a"], &[]);
        client.refuse = Some(capacity_full(reset));
        let error = run(&client, &job(), &Task { fits: true })
            .await
            .unwrap_err();
        let TaskError::AccountWait { wait, .. } = error else {
            panic!("full capacity failed the run: {error:?}");
        };
        assert_eq!(wait.code, "no_route:concurrency_full");
        assert_eq!(wait.send, SendKind::Dream);
        assert_eq!(wait.until_ms, reset.unwrap_or(wait.at_ms + DEFAULT_WAIT_MS));
        assert_eq!(client.selects.lock().unwrap().len(), 1);
        assert!(client.sends.lock().unwrap().is_empty());
        assert!(client.reports.lock().unwrap().is_empty());
    }
}

/// A run the runner ends with `concurrency_full` (llm-runner's
/// `errors::is_wait`) ends the task run as a wait until routing's reset: no
/// retry or other model, and routing hears the decision cancelled, not
/// failed.
#[tokio::test(start_paused = true)]
async fn a_run_ended_for_full_capacity_is_a_wait_not_a_failed_model() {
    let reset = now_ms() + 10 * 60_000;
    let client = Client::new(&["p/a", "p/b"], &[Ends::Full(reset as u64)]);
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    let TaskError::AccountWait { wait, .. } = error else {
        panic!("full capacity failed the run: {error:?}");
    };
    assert_eq!(wait.code, "concurrency_full");
    assert_eq!(wait.until_ms, reset);
    assert_eq!(client.children(), ["mc-dream:17:0.0"]);
    assert_eq!(*client.reports.lock().unwrap(), ["decision-a cancelled"]);
}

/// The runner would go on with the paused run by itself, so no second one
/// starts while its cancel is unanswered.
#[tokio::test(start_paused = true)]
async fn an_unanswered_cancel_of_a_spend_limited_run_ends_the_task_run() {
    let paused = crate::summary::spend_limit_fixture::paused(now_ms() + 60_000, None);
    let mut client = Client::new(&["p/a", "p/b"], &[Ends::Result(Box::new(paused))]);
    client.status = Some(RunStatus::new(states::PAUSED));
    client.cancel_delay = Some(Duration::from_secs(10));
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    assert!(matches!(error, TaskError::Failed { .. }), "{error:?}");
    assert_eq!(client.children(), ["mc-dream:17:0.0"]);
}

#[cfg(test)]
fn spend_limited(reset: i64) -> Ends {
    Ends::Result(Box::new(crate::summary::spend_limit_fixture::paused(
        reset, None,
    )))
}

#[tokio::test(start_paused = true)]
async fn a_spend_limited_route_leaves_the_same_model_of_another_provider() {
    let mut client = Client::new(
        &["metered/m", "subscription/m"],
        &[spend_limited(now_ms() + 60_000), Ends::Reply("ok")],
    );
    client.status = Some(RunStatus::new(states::PAUSED));
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.model.provider, "subscription");
    let selects = client.selects.lock().unwrap();
    assert_eq!(selects[1].exclude, Some(vec!["metered/m".to_owned()]));
    assert_eq!(selects[1].exclude_providers, None);
    assert_eq!(
        *client.reports.lock().unwrap(),
        ["decision-m cancelled", "decision-m completed"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_task_run_waits_when_every_route_is_spend_limited() {
    let sooner = now_ms() + 30 * 60_000;
    let mut client = Client::new(
        &["p/a", "p/b"],
        &[
            spend_limited(sooner + 6 * 60 * 60_000),
            spend_limited(sooner),
        ],
    );
    client.status = Some(RunStatus::new(states::PAUSED));
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    let TaskError::AccountWait { wait, usage, .. } = error else {
        panic!("a limit failed the run: {error:?}");
    };
    assert_eq!((wait.code.as_str(), wait.until_ms), ("spend_limit", sooner));
    assert_eq!(usage, None);
    assert_eq!(client.cancels.lock().unwrap().len(), 2);
}

/// More routes are limited than one run may try, so it ends without having
/// asked routing for the last of them.
#[tokio::test(start_paused = true)]
async fn a_task_run_waits_when_all_routes_it_may_try_are_spend_limited() {
    const ROUTES: [&str; 8] = ["a/m", "b/m", "c/m", "d/m", "e/m", "f/m", "g/m", "h/m"];
    let tries = 1 + MAX_FALLBACKS;
    assert!(ROUTES.len() > tries);
    let reset = now_ms() + 30 * 60_000;
    let mut client = Client::new(&ROUTES, &vec![spend_limited(reset); ROUTES.len()]);
    client.status = Some(RunStatus::new(states::PAUSED));
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    let TaskError::AccountWait { wait, .. } = error else {
        panic!("a limit failed the run: {error:?}");
    };
    assert_eq!((wait.code.as_str(), wait.until_ms), ("spend_limit", reset));
    assert_eq!(client.cancels.lock().unwrap().len(), tries);
}

/// A runner that refuses at the limit needs no cancel, and another route does
/// the work at once.
#[tokio::test(start_paused = true)]
async fn a_send_refused_at_a_spending_limit_goes_to_another_route() {
    let mut client = Client::new(&["metered/m", "subscription/m"], &[Ends::Reply("ok")]);
    client
        .send_errors
        .get_mut()
        .unwrap()
        .push_back(crate::summary::spend_limit_fixture::refused(
            now_ms() + 60_000,
        ));
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.model.provider, "subscription");
    assert!(client.cancels.lock().unwrap().is_empty());
    assert_eq!(
        *client.reports.lock().unwrap(),
        ["decision-m cancelled", "decision-m completed"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_paid_nightly_run_ends_at_the_limit_and_its_usage_is_counted_once() {
    let reset = now_ms() + 60_000;
    let mut error = cortexkit_role_llm_runner::run::RunError::new(
        "permanent",
        "the limit is reached",
        "spend_limit_reached",
    );
    error.detail = crate::summary::spend_limit_fixture::refused(reset).detail;
    let mut ended = RunResult::new("run", states::ERROR).with_error(error);
    let mut paid = cortexkit_role_llm_runner::usage::RunUsage::default();
    paid.steps = 1;
    paid.input_tokens = Some(8_000);
    ended.usage = Some(paid);
    let mut client = Client::new(
        &[],
        &[Ends::Result(Box::new(ended)), Ends::Spent("ok", 500)],
    );
    client.covered_router = true;
    client.covered_runners = vec!["rpaid", "rfree"];
    *client.route_script.get_mut().unwrap() = [Ok("metered/paid"), Ok("local/free")].into();
    let reply = run(&client, &job(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.model.provider, "local");
    assert_eq!(reply.usage.unwrap().prompt_tokens, Some(8_500));
    assert_eq!(client.children(), ["mc-dream:17:0.0", "mc-dream:17:1.0"]);
    assert!(client.cancels.lock().unwrap().is_empty());
    assert_eq!(
        *client.reports.lock().unwrap(),
        ["decision-paid cancelled", "decision-free completed"]
    );
    assert_eq!(
        *client.report_inputs.lock().unwrap(),
        [Some(8_000), Some(500)]
    );
    let selects = client.selects.lock().unwrap();
    assert_eq!(selects.len(), 2);
    assert!(selects[0].cost.is_none());
    assert_eq!(
        selects[1].cost.as_ref().map(|cost| cost.as_str()),
        Some("nothing_extra")
    );
    assert!(selects[1].exclude.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_covered_nightly_decision_is_cancelled_if_its_runner_cannot_use_it() {
    let mut client = Client::new(&[], &[Ends::Reply("not sent")]);
    client.covered_router = true;
    client.covered_runners = vec!["rpaid"];
    *client.route_script.get_mut().unwrap() = [Ok("metered/paid"), Ok("local/free")].into();
    client
        .send_errors
        .get_mut()
        .unwrap()
        .push_back(crate::summary::spend_limit_fixture::refused(
            now_ms() + 60_000,
        ));
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    assert!(matches!(error, TaskError::AccountWait { wait, .. } if wait.code == "spend_limit"));
    assert_eq!(client.children(), ["mc-dream:17:0.0"]);
    assert_eq!(
        *client.reports.lock().unwrap(),
        ["decision-paid cancelled", "decision-free cancelled"]
    );
}

#[tokio::test(start_paused = true)]
async fn restarted_nightly_batches_keep_the_task_restriction_after_a_successful_batch() {
    use crate::summary::account_wait::WorkKey;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let task = Task { fits: true };
    let key = WorkKey::nightly("project", "project-with-a-limit", "nightly-review");
    let mut client = Client::new(&[], &[]);
    client.covered_router = true;
    client.covered_runners = vec!["rpaid"];
    *client.route_script.get_mut().unwrap() = [Ok("metered/paid"), Ok("local/free")].into();
    client
        .send_errors
        .get_mut()
        .unwrap()
        .push_back(crate::summary::spend_limit_fixture::refused(
            now_ms() + 3_600_000,
        ));
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let first = run_inner(
        &client,
        &job(),
        Some(&task),
        None,
        None,
        None,
        Some((&db, key.clone())),
    )
    .await;
    assert!(matches!(first, Err(TaskError::AccountWait { .. })));
    assert!(key.get(&db).unwrap().is_some());
    drop(db);

    let db = crate::context_db::ContextDb::open(&path).unwrap();
    for (supported, next) in [(false, "unused"), (true, "ok"), (true, "ok")] {
        let mut client = Client::new(&["local/free"], &[Ends::Reply(next)]);
        client.covered_router = true;
        if supported {
            client.covered_runners = vec!["rfree"];
        }
        let result = run_inner(
            &client,
            &job(),
            Some(&task),
            None,
            None,
            None,
            Some((&db, key.clone())),
        )
        .await;
        let selects = client.selects.lock().unwrap();
        assert_eq!(selects.len(), 1);
        assert_eq!(selects[0].cost, Some(routing::NOTHING_EXTRA));
        assert_eq!(result.is_ok(), supported, "{result:?}");
        if !supported {
            assert!(client.children().is_empty());
            assert_eq!(*client.reports.lock().unwrap(), ["decision-free cancelled"]);
        }
        assert!(
            key.get(&db).unwrap().is_some(),
            "only the whole task can clear the restriction"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_paid_failure_does_not_hide_the_limit_when_nightly_selects_run_out() {
    let reset = now_ms() + 120_000;
    let mut client = Client::new(&[], &[Ends::Spent("bad first reply", 8_000)]);
    client.covered_router = true;
    client.covered_runners = vec!["rlimited", "rsecond", "rthird"];
    *client.route_script.get_mut().unwrap() = [
        Ok("metered/failed"),
        Ok("metered/limited"),
        Ok("subscription/second"),
        Ok("local/third"),
    ]
    .into();
    client.send_error_at = 2;
    client
        .send_errors
        .get_mut()
        .unwrap()
        .extend((0..3).map(|_| crate::summary::spend_limit_fixture::refused(reset)));
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    let TaskError::AccountWait {
        wait,
        usage: Some(usage),
        pre_admission_no_model: false,
        prior_failure: None,
    } = error
    else {
        panic!("expected a spending hold with the first route's usage, got {error:?}");
    };
    assert_eq!(wait.code, "spend_limit");
    assert_eq!(wait.spend_limit().unwrap().ends_ms, reset);
    assert_eq!(usage.prompt_tokens, Some(8_000));
    let selects = client.selects.lock().unwrap();
    assert_eq!(selects.len(), 4);
    assert!(selects[1].cost.is_none());
    assert!(selects[2..]
        .iter()
        .all(|request| request.cost == Some(routing::NOTHING_EXTRA)));
    assert_eq!(
        *client.reports.lock().unwrap(),
        [
            "decision-failed failed",
            "decision-limited cancelled",
            "decision-second cancelled",
            "decision-third cancelled"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_later_nightly_selection_still_requires_the_cost_echo() {
    let mut client = Client::new(
        &[],
        &[Ends::Spent("bad covered reply", 500), Ends::Reply("ok")],
    );
    client.covered_router = true;
    client.covered_runners = vec!["rpaid", "rfirst", "rsecond"];
    client.no_cost_echo = Some("local/second");
    *client.route_script.get_mut().unwrap() =
        [Ok("metered/paid"), Ok("local/first"), Ok("local/second")].into();
    client
        .send_errors
        .get_mut()
        .unwrap()
        .push_back(crate::summary::spend_limit_fixture::refused(
            now_ms() + 120_000,
        ));
    let error = run(&client, &job(), &Task { fits: true })
        .await
        .unwrap_err();
    assert!(matches!(error, TaskError::AccountWait { wait, .. } if wait.code == "spend_limit"));
    let selects = client.selects.lock().unwrap();
    assert_eq!(selects.len(), 3);
    assert!(selects[0].cost.is_none());
    assert!(selects[1..]
        .iter()
        .all(|request| request.cost == Some(routing::NOTHING_EXTRA)));
    assert_eq!(client.children(), ["mc-dream:17:0.0", "mc-dream:17:1.0"]);
    assert_eq!(
        *client.reports.lock().unwrap(),
        [
            "decision-paid cancelled",
            "decision-first failed",
            "decision-second cancelled"
        ]
    );
}

fn verify() -> TaskRun<'static> {
    TaskRun {
        demand: DREAM_DEMANDS
            .iter()
            .find(|demand| demand.kind == "verify")
            .unwrap(),
        run_id: "18",
        project_root: "/work/project",
        reader: Some(&AFT),
        remaining_tokens: u64::MAX,
        attribution: None,
    }
}

/// A task that reads code gets AFT's reader tools through a fetch plan: no
/// inline system prompt or tool list, its text as the plan's text item, and
/// the kind's step bound.
#[tokio::test(start_paused = true)]
async fn a_code_reading_task_gets_the_reader_tools_through_a_plan() {
    let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    client.plans = vec!["ra"];
    client.catalog = Ok(vec![("read", &["code.read/v1"]), ("grep", &[])]);
    let reply = run(&client, &verify(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.text, "ok");
    let sends = client.sends.lock().unwrap();
    let (_, request) = &sends[0];
    let plan = request.plan.as_ref().expect("a plan");
    assert_eq!(
        plan["tool_items"],
        json!([{"params": {}, "preset": "reader", "provider": "aft"}])
    );
    assert_eq!(
        plan["system_text_items"][0]["params"]["text"],
        json!("You classify memories.")
    );
    assert_eq!(
        plan["composition"]["providers"][0]["tools"],
        json!([
            {"capabilities": [], "name": "grep"},
            {"capabilities": ["code.read/v1"], "name": "read"},
        ])
    );
    assert!(request.runner_params.get("system").is_none());
    assert!(request.runner_params.get("tools").is_none());
    assert_eq!(request.runner_params["stop_when"], json!({"max_steps": 60}));
    assert!(request.cache.is_none());
}

/// AFT 0.75 gave the runner a tag that it hadn't given Magic Context.
/// The refused send wrote nothing: it goes out again with that tag, once.
#[tokio::test(start_paused = true)]
async fn a_plan_with_other_tool_tags_goes_out_again_with_the_runners() {
    let refused = || {
        let mut error = ClientError::refused("plan_stale", "the plan no longer matches");
        error.detail = Some(json!({"differences": [{
            "kind": "capabilities", "provider": "aft", "tool": "read",
            "expected": ["code.read/v1"], "got": ["code.read/v1", "output.read/v1"],
        }]}));
        error
    };
    let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    client.plans = vec!["ra"];
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    client.send_errors.get_mut().unwrap().push_back(refused());
    let reply = run(&client, &verify(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.text, "ok");
    {
        let sends = client.sends.lock().unwrap();
        let [(first_child, first), (child, again)] = &sends[..] else {
            panic!("{} sends", sends.len());
        };
        assert_eq!(first_child.session, child.session);
        assert_eq!(first.send_id, again.send_id);
        assert_eq!(first.prompt, again.prompt);
        let tags = |request: &SendRequest| {
            request.plan.as_ref().unwrap()["composition"]["providers"][0]["tools"][0]
                ["capabilities"]
                .clone()
        };
        assert_eq!(tags(first), json!(["code.read/v1"]));
        assert_eq!(tags(again), json!(["code.read/v1", "output.read/v1"]));
    }

    // Refused again with the runner's own tags, it isn't sent a third time.
    let mut client = Client::new(&["p/a"], &[]);
    client.plans = vec!["ra"];
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    let errors = client.send_errors.get_mut().unwrap();
    errors.extend([refused(), refused()]);
    run(&client, &verify(), &Task { fits: true })
        .await
        .unwrap_err();
    assert_eq!(client.sends.lock().unwrap().len(), 2);
}

/// The runner fetches the plan's tool item by itself, so the item must ask
/// for the reader Magic Context checked: confined for a provider that can,
/// and as ever for one that can't.
#[tokio::test(start_paused = true)]
async fn a_code_reading_task_asks_for_the_same_confined_reader_in_its_fetch_and_its_plan() {
    for (confining, params) in [
        (vec!["aft"], json!({"confine": "root"})),
        (vec![], json!({})),
    ] {
        let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
        client.plans = vec!["ra"];
        client.catalog = Ok(vec![("read", &["code.read/v1"])]);
        client.confining = confining;
        let reader = select_reader(&client, "/work/project").await.unwrap();
        let job = TaskRun {
            reader: Some(&reader),
            ..verify()
        };
        run(&client, &job, &Task { fits: true }).await.unwrap();
        // The choice of the provider, then the child's own tools.
        assert_eq!(
            *client.reader_params.lock().unwrap(),
            [params.clone(), params.clone()]
        );
        let sends = client.sends.lock().unwrap();
        assert_eq!(
            sends[0].1.plan.as_ref().unwrap()["tool_items"],
            json!([{"params": params, "preset": "reader", "provider": "aft"}])
        );
    }
}

/// A refusal between the choice and the child's own fetch leaves the child
/// unsent; the same tools are never asked for without the confinement.
#[tokio::test(start_paused = true)]
async fn a_refused_confined_reader_fails_the_run_without_an_open_request() {
    let mut client = Client::new(&["p/a", "p/b"], &[]);
    client.plans = vec!["ra", "rb"];
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    client.confining = vec!["aft"];
    let reader = select_reader(&client, "/work/project").await.unwrap();
    client
        .reader_refusals
        .lock()
        .unwrap()
        .push_back(ClientError::refused(
            "confine_requires_scoped_worker",
            "no scope",
        ));
    let job = TaskRun {
        reader: Some(&reader),
        ..verify()
    };
    let error = run(&client, &job, &Task { fits: true }).await.unwrap_err();
    let TaskError::Failed { error, .. } = error else {
        panic!("{error:?}");
    };
    assert_eq!(
        error,
        "the code-reading tools: confine_requires_scoped_worker: no scope"
    );
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(
        *client.reader_params.lock().unwrap(),
        [json!({"confine": "root"}), json!({"confine": "root"})]
    );
}

/// A provider whose store is still opening can't confine yet. The run waits
/// for it instead of failing.
#[tokio::test(start_paused = true)]
async fn a_run_waits_for_a_provider_that_cannot_confine_yet() {
    let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    client.plans = vec!["ra"];
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    client.confining = vec!["aft"];
    let reader = select_reader(&client, "/work/project").await.unwrap();
    client
        .reader_refusals
        .lock()
        .unwrap()
        .push_back(ClientError::refused(
            "confine_policy_unavailable",
            "opening",
        ));
    let job = TaskRun {
        reader: Some(&reader),
        ..verify()
    };
    let reply = run(&client, &job, &Task { fits: true }).await.unwrap();
    assert_eq!(reply.text, "ok");
    assert_eq!(
        *client.reader_params.lock().unwrap(),
        vec![json!({"confine": "root"}); 3]
    );
}

/// A runner that takes no plan can't give the task tools: its model is
/// passed over unsent, and the next one runs.
#[tokio::test(start_paused = true)]
async fn a_runner_without_plans_is_passed_over() {
    let mut client = Client::new(&["p/a", "p/b"], &[Ends::Reply("ok")]);
    client.plans = vec!["rb"];
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    let reply = run(&client, &verify(), &Task { fits: true }).await.unwrap();
    assert_eq!(reply.runner, "rb");
    assert_eq!(client.children(), ["mc-dream:18:1.0"]);
    assert_eq!(
        *client.reports.lock().unwrap(),
        ["decision-a cancelled", "decision-b completed"]
    );
}

/// A reader catalog that could change the project, or none at all, fails the
/// run at once: no other model would get safe tools either.
#[tokio::test(start_paused = true)]
async fn unsafe_or_missing_reader_tools_fail_the_run_unsent() {
    for catalog in [
        Ok(vec![("read", &[][..]), ("bash", &[][..])]),
        Err("aft is down"),
    ] {
        let mut client = Client::new(&["p/a", "p/b"], &[]);
        client.plans = vec!["ra", "rb"];
        client.catalog = catalog;
        let error = run(&client, &verify(), &Task { fits: true })
            .await
            .unwrap_err();
        assert!(matches!(error, TaskError::Failed { .. }), "{error:?}");
        assert!(client.sends.lock().unwrap().is_empty());
        assert_eq!(client.selects.lock().unwrap().len(), 1);
        assert_eq!(*client.reports.lock().unwrap(), ["decision-a cancelled"]);
    }
}

/// The `retention_policy` a declaring runner is sent to keep a child `days`
/// days.
#[cfg(test)]
fn kept(days: u32) -> serde_json::Value {
    json!({"keep": {"days": days}, "archive_after_days": 0, "backup": false, "request_dumps": false})
}

#[tokio::test(start_paused = true)]
async fn a_declaring_runner_is_asked_to_keep_every_dreamer_child_seven_days() {
    let mut client = Client::new(
        &["p/a"],
        &[Ends::transient("overloaded"), Ends::Reply("ok")],
    );
    client.retention = Some(SessionRetention { max_days: Some(30) });
    run(&client, &job(), &Task { fits: true }).await.unwrap();
    let sends = client.sends.lock().unwrap();
    // A retry runs in a new child, so its send creates that child too.
    assert_eq!(sends.len(), 2);
    for (_, request) in sends.iter() {
        assert_eq!(
            serde_json::to_value(request).unwrap()["retention_policy"],
            kept(7)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_runner_allowing_three_days_is_asked_to_keep_a_dreamer_child_three() {
    let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    client.retention = Some(SessionRetention { max_days: Some(3) });
    run(&client, &job(), &Task { fits: true }).await.unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(
        serde_json::to_value(&sends[0].1).unwrap()["retention_policy"],
        kept(3)
    );
}

#[tokio::test(start_paused = true)]
async fn a_later_send_in_a_dreamer_child_carries_no_policy() {
    let mut client = Client::new(&[], &[Ends::Reply("ok"), Ends::Reply("ok")]);
    client.retention = Some(SessionRetention { max_days: Some(30) });
    let model = ModelRef::new("p", "a");
    let child = Child {
        session: SessionRef::new("ra", "ha", child_session("17", 0, 0)),
        payer: crate::client::Payer::Unnamed,
        project_root: Some("/work/project".into()),
    };
    let mut how = Model {
        model: &model,
        decision_id: "decision-a",
        output_tokens: 1000,
        system: "You classify memories.",
        deadline: tokio::time::Instant::now() + RUN_TIMEOUT,
        continuation: false,
        creates_child: true,
        attribution: None,
        keep_child: true,
        send: SendKind::Dream,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        plan: None,
    };
    send_and_wait(&client, &child, "first", "prompt", &how, &mut None)
        .await
        .unwrap();
    how.continuation = true;
    how.creates_child = false;
    send_and_wait(&client, &child, "second", "follow-up", &how, &mut None)
        .await
        .unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(
        serde_json::to_value(&sends[0].1).unwrap()["retention_policy"],
        kept(7)
    );
    assert_eq!(sends[1].1.retention_policy, None);
    assert!(!serde_json::to_string(&sends[1].1)
        .unwrap()
        .contains("retention"));
}

#[tokio::test(start_paused = true)]
async fn nightly_run_uses_resolved_limits_with_per_field_fallback() {
    let rule = || LimitSource::new(LimitFrom::Rule);
    for (limits, prompt, output) in [
        (
            ResolvedLimits::new()
                .with_context_tokens(100_000, rule())
                .with_output_tokens(11_000, rule()),
            "100000 11000",
            11_000,
        ),
        (
            ResolvedLimits::new().with_context_tokens(100_000, rule()),
            "100000 25000",
            25_000,
        ),
        (
            ResolvedLimits::new().with_output_tokens(11_000, rule()),
            "200000 11000",
            11_000,
        ),
        (
            ResolvedLimits::new().with_output_tokens(64_000, rule()),
            "200000 32000",
            32_000,
        ),
    ] {
        let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
        client.resolved_limits = Some(limits);
        run(&client, &job(), &Task { fits: true }).await.unwrap();
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].1.prompt.as_deref(), Some(prompt));
        assert_eq!(
            sends[0].1.runner_params["generation"]["max_output_tokens"],
            output
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_runner_without_session_retention_gets_the_same_dreamer_send_bytes_as_before() {
    let client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    run(&client, &job(), &Task { fits: true }).await.unwrap();
    let sends = client.sends.lock().unwrap();
    let mut send = sends[0].1.clone();
    assert_eq!(
        send.runner_params.remove("on_restart"),
        Some(json!("resume"))
    );
    // The bytes a dreamer child's creating send had before runners could be
    // asked to keep it, written out rather than rebuilt by the code under
    // test.
    assert_eq!(
        serde_json::to_string(&send).unwrap(),
        r#"{"prompt":"200000 32000","send_id":"mc-dream:17:0.0","route_decision_id":"decision-a","generation":{"max_output_tokens":32000},"model":{"model":"a","provider":"p"},"stop_when":{"max_steps":1},"system":"You classify memories.","tools":[]}"#
    );
}

/// A code-reading task with the step cap ([`STEP_CAP`]), accepting only the
/// reply `"ok"`, as verify's and map-memories' batches are.
#[cfg(test)]
struct CappedTask;

/// The finalize message [`CappedTask`] gives its capped runs.
#[cfg(test)]
const STOP: &str = "Stop reading and answer.";

#[cfg(test)]
impl TaskInput for CappedTask {
    fn system(&self) -> &str {
        "You verify memories."
    }
    fn prompt(&self, _: Window, _: u64) -> Option<String> {
        Some("memory 1".into())
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        Task { fits: true }.accepts(reply)
    }
    fn step_cap(&self) -> Option<StepCap> {
        Some(StepCap {
            steps: STEP_CAP,
            finalize: STOP,
        })
    }
}

/// A client whose runners all take plans, with AFT's reader tools.
pub(crate) fn reading_client(routes: &[&'static str], ends: &[Ends]) -> Client {
    let mut client = Client::new(routes, ends);
    client.plans = vec!["ra", "rb", "rc"];
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    client
}

#[tokio::test(start_paused = true)]
async fn nightly_restart_resumes_the_same_run_and_counts_usage_once() {
    let mut finished = completed("ok", None);
    finished.usage = Some(
        serde_json::from_value(json!({
            "steps": 2,
            "unreported_steps": 0,
            "input_tokens": 300,
            "cached_input_tokens": 50,
            "output_tokens": 25,
        }))
        .unwrap(),
    );
    let client = reading_client(
        &["p/a"],
        &[Ends::restart(vec![
            Ends::Active,
            Ends::Result(Box::new(finished)),
        ])],
    );
    let reply = run(&client, &verify(), &CappedTask).await.unwrap();
    assert_eq!(reply.child, "mc-dream:18:0.0");
    assert_eq!(reply.text, "ok");
    assert_eq!(reply.steps, Some(2));
    assert_eq!(usage_tokens(reply.usage.as_ref()), (350, 25));
    assert_eq!(client.children(), ["mc-dream:18:0.0"]);
    assert_eq!(*client.run_reads.lock().unwrap(), ["run"; 4]);
    assert_eq!(*client.reports.lock().unwrap(), ["decision-a completed"]);
    assert_eq!(*client.report_ids.lock().unwrap(), [Some(reply.child)]);
    assert!(client.cancels.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn nightly_restart_resume_expired_takes_the_interrupted_fallback() {
    for reason in ["runner_shutdown", "restart_resume_expired"] {
        let mut interrupted = RunResult::new("run", states::INTERRUPTED);
        interrupted.reason = Some(reason.into());
        let end = Ends::Result(Box::new(interrupted));
        let first = if reason == "restart_resume_expired" {
            Ends::restart(vec![end])
        } else {
            end
        };
        let no_fallback = reading_client(&["p/a"], std::slice::from_ref(&first));
        assert_eq!(
            run(&no_fallback, &verify(), &CappedTask)
                .await
                .unwrap_err()
                .to_string(),
            format!("the run ended interrupted: {reason} (child mc-dream:18:0.0)")
        );
        let client = reading_client(&["p/a", "p/b"], &[first, Ends::Reply("ok")]);
        let (result, log) =
            crate::test_log::logged_async(run(&client, &verify(), &CappedTask)).await;
        let reply = result.unwrap();
        assert_eq!(reply.model.model, "b");
        assert_eq!(client.children(), ["mc-dream:18:0.0", "mc-dream:18:1.0"]);
        assert_eq!(
            *client.reports.lock().unwrap(),
            ["decision-a failed", "decision-b completed"]
        );
        assert!(
            log.lines()
                .any(|line| line.contains("a child run ended without completing")
                    && line.contains(reason)),
            "{log}"
        );
    }
}

/// A capped task's run stops at the cap; the child is then sent the
/// finalize message once, in the same conversation and for one step, and
/// that reply is the run's answer.
#[tokio::test(start_paused = true)]
async fn a_run_at_its_step_cap_is_told_once_to_answer_and_that_answer_is_used() {
    let client = reading_client(
        &["p/a", "p/b"],
        &[Ends::StepCapped(STEP_CAP), Ends::Spent("ok", 500)],
    );
    let reply = run(&client, &verify(), &CappedTask).await.unwrap();
    assert_eq!(reply.text, "ok");
    assert_eq!(reply.child, "mc-dream:18:0.0");
    // Both runs' steps, and both sends' tokens.
    assert_eq!(reply.steps, Some(STEP_CAP + 1));
    assert_eq!(reply.usage.unwrap().prompt_tokens, Some(1_500));
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2, "the finalize message goes out once");
    let (first_child, first) = &sends[0];
    assert_eq!(
        first.runner_params["stop_when"],
        json!({"max_steps": STEP_CAP})
    );
    assert!(first.plan.is_some());
    let (child, finalize) = &sends[1];
    assert_eq!(child.session.session, first_child.session.session);
    assert_eq!(finalize.prompt.as_deref(), Some(STOP));
    assert_eq!(finalize.send_id, "mc-dream:18:0.0:finalize");
    assert_eq!(finalize.runner_params["on_restart"], "resume");
    assert_eq!(finalize.runner_params["stop_when"], json!({"max_steps": 1}));
    // The child keeps its plan; a later send carries none of what created
    // it.
    assert!(finalize.plan.is_none());
    assert!(finalize.runner_params.get("system").is_none());
    assert!(finalize.runner_params.get("tools").is_none());
    assert!(finalize.cache.is_none());
    assert!(finalize.session_class.is_none());
    assert!(finalize.retention_policy.is_none());
    drop(sends);
    assert_eq!(client.selects.lock().unwrap().len(), 1);
    assert_eq!(*client.reports.lock().unwrap(), ["decision-a completed"; 2]);
    assert_eq!(
        *client.report_ids.lock().unwrap(),
        [
            Some("mc-dream:18:0.0".into()),
            Some("mc-dream:18:0.0:finalize".into())
        ]
    );
}

/// An answer to the finalize message the task can't use, or a finalize run
/// that asks for another read, skips the batch: no other model is tried, and
/// the skip carries the whole run's steps and tokens.
#[tokio::test(start_paused = true)]
async fn a_capped_run_without_a_usable_answer_is_skipped_without_another_model() {
    for (last, problem) in [
        (
            Ends::Spent("no manifest here", 500),
            "not ok: no manifest here",
        ),
        (Ends::StepCapped(1), "asked for another read"),
    ] {
        let client = reading_client(&["p/a", "p/b"], &[Ends::StepCapped(STEP_CAP), last]);
        let error = run(&client, &verify(), &CappedTask).await.unwrap_err();
        let TaskError::Skipped(skipped) = error else {
            panic!("a capped run without an answer was not skipped: {error:?}");
        };
        assert!(skipped.reason.contains(problem), "{}", skipped.reason);
        assert!(
            skipped.reason.contains("mc-dream:18:0.0"),
            "{}",
            skipped.reason
        );
        assert_eq!(skipped.reply.child, "mc-dream:18:0.0");
        assert_eq!(skipped.reply.steps, Some(STEP_CAP + 1));
        assert!(skipped.reply.usage.is_some());
        assert_eq!(client.sends.lock().unwrap().len(), 2);
        assert_eq!(client.selects.lock().unwrap().len(), 1);
        assert_eq!(*client.reports.lock().unwrap(), ["decision-a failed"; 2]);
    }
}

/// The code-reading tasks without a step cap (refresh-primers,
/// maintain-docs) keep their kind's step bound, and take a run stopped at it
/// as a failed model, as before: no finalize message, the next model tried.
#[tokio::test(start_paused = true)]
async fn an_uncapped_task_takes_a_run_stopped_at_its_step_limit_as_a_failed_model() {
    for kind in ["refresh-primers", "maintain-docs"] {
        let demand = DREAM_DEMANDS
            .iter()
            .find(|demand| demand.kind == kind)
            .unwrap();
        let job = TaskRun { demand, ..verify() };
        let client = reading_client(
            &["p/a", "p/b"],
            &[Ends::StepCapped(demand.max_steps), Ends::Reply("ok")],
        );
        let reply = run(&client, &job, &Task { fits: true }).await.unwrap();
        assert_eq!(reply.runner, "rb");
        {
            let sends = client.sends.lock().unwrap();
            assert_eq!(sends.len(), 2);
            assert_eq!(
                sends[0].1.runner_params["stop_when"],
                json!({"max_steps": demand.max_steps})
            );
            assert_ne!(sends[1].1.prompt.as_deref(), Some(STOP));
        }
        assert_eq!(client.children(), ["mc-dream:18:0.0", "mc-dream:18:1.0"]);
        assert_eq!(
            *client.reports.lock().unwrap(),
            ["decision-a failed", "decision-b completed"]
        );

        // Every model stopped so fails the run with the reason it always had.
        let client = reading_client(
            &["p/a", "p/b", "p/c"],
            &[
                Ends::StepCapped(demand.max_steps),
                Ends::StepCapped(demand.max_steps),
                Ends::StepCapped(demand.max_steps),
            ],
        );
        let error = run(&client, &job, &Task { fits: true }).await.unwrap_err();
        assert!(
            matches!(&error, TaskError::Failed { error, unusable_reply: false, .. } if error.starts_with("the run ended max_steps: ") && error.contains("mc-dream:18:2.0")),
            "{error:?}"
        );
    }
}

/// Through the runner's real wait: a run that ends `max_steps` is a failure
/// naming that state for every caller of `send_and_wait`, and a run marked
/// step-capped, with its steps, for the dreamer's own send.
#[tokio::test(start_paused = true)]
async fn a_run_ended_at_its_step_limit_is_a_failure_or_a_capped_run_by_caller() {
    let model = ModelRef::new("p", "a");
    let child = Child {
        session: SessionRef::new("ra", "ha", child_session("17", 0, 0)),
        payer: crate::client::Payer::Unnamed,
        project_root: Some("/work/project".into()),
    };
    let how = Model {
        model: &model,
        decision_id: "decision-a",
        output_tokens: 1000,
        system: "You verify memories.",
        deadline: tokio::time::Instant::now() + RUN_TIMEOUT,
        continuation: false,
        creates_child: true,
        attribution: None,
        keep_child: true,
        send: SendKind::Dream,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        plan: None,
    };
    let client = Client::new(&[], &[Ends::StepCapped(7), Ends::StepCapped(7)]);
    let mut usage = None;
    let error = send_and_wait(&client, &child, "first", "prompt", &how, &mut usage)
        .await
        .err()
        .expect("a run stopped at its step limit fails a caller that takes none");
    assert!(
        matches!(&error, SummaryError::Failed(reason) if reason == "the run ended max_steps: no reason given"),
        "{error}"
    );
    // Its tokens still count.
    assert_eq!(usage.unwrap().prompt_tokens, Some(1_000));

    let ended = send_and_wait_stepped(&client, &child, "second", "prompt", &how, &mut None)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(ended.step_capped);
    assert_eq!(ended.reply.steps, Some(7));
    assert!(!ended.reply.length_capped);
    assert_eq!(
        ended
            .completed()
            .err()
            .map(|error| error.to_string())
            .as_deref(),
        Some("the run ended max_steps: no reason given")
    );
}
