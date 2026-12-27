//! ck-mc over the subc daemon (the CortexKit module bus that routes calls
//! between module processes): the handler that serves the provider ops, and
//! the client that calls a session's runner back.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::runner_capabilities::declarer;
use cortexkit_role_compaction::notice::NoticeRequest;
use cortexkit_role_compaction::read::{Entry, ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{
    AppliedViewAnswer, AppliedViewRequest, ApplyViewAnswer, ApplyViewRequest,
};
use cortexkit_role_compaction::wire::{self, codes, Refusal};
use cortexkit_role_compaction::{
    ops, COMPACTION_PROVIDES, COMPACTION_ROLE, COMPACTION_RUNNER_ROLE, LLM_RUNNER_ROLE,
};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest, RunStatus, RunStatusRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_llm_runner::send_status::{SendStatusReply, SendStatusRequest};
use cortexkit_role_step_transform_provider as step;
use cortexkit_role_tool_provider::result::{ContentPart, ToolResult};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use step::answer::{HookAnswer, Operation};
use step::hook::HookCall;
use step::subscription::{
    Declaration, DeclareRequest, DeclaredSubscription, Hook, OnUnavailable, Op,
};
use subc_client_rs::{
    async_trait, BindDecision, CallMode, CallOptions, ConsumerOptions, HandlerOutcome,
    ModuleHandler, RequestCtx, RouteBindRequest, RouteHandle, SubcConsumer,
};
use subc_protocol::manifest::{
    CapabilityDeclarations, Concurrency, ConsumerRole, ExecutionMode, IdentityScope,
    LaunchNonceSource, ModuleManifest, OperationDelivery, ProviderRole, Tool,
};
use subc_protocol::provider_declarations::ProviderDeclarations;
use subc_protocol::scope::{ScopeKind, ScopeParent, ScopeSelector, ScopeStamp};
use subc_protocol::tool_call::ToolCallRequest;
use subc_protocol::Principal;
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::sync::OnceCell;

use crate::dreamer::tasks::keeper::tools::{self as keeper_tools, ReadTiming as KeeperReadTiming};

#[path = "transport_catalog.rs"]
mod catalog;
#[path = "transport_child_tools.rs"]
mod child_tools;
#[path = "transport_codemode.rs"]
mod codemode;
#[path = "transport_project_removal.rs"]
mod project_removal;
#[path = "transport_session_tool.rs"]
mod session_tool;

/// A `harness_move.list_page` reply as it travels on the chat's
/// `compaction-runner` route: the page itself, bare. The compaction
/// contract's wire rule (W1.1 of `cortexkit-role-compaction`) makes a
/// successful answer's body the op's answer object, as `session.entries`
/// is read; refusals come as transport error frames (W1.3). Answers the
/// page's bytes, which the list reader checks field by field. A body that
/// is not a JSON object, or that wraps the page in `{"result": …}` (another
/// route's rule), is refused here as `invalid_reply`.
pub(crate) fn decode_list_page(reply: &[u8]) -> Result<Vec<u8>, ClientError> {
    let invalid = |why: &str| ClientError {
        code: Some("invalid_reply".to_owned()),
        ..ClientError::new(format!("{}: {why}", crate::harness_switch::list::LIST_PAGE))
    };
    let page: Value = serde_json::from_slice(reply)
        .map_err(|error| invalid(&format!("the reply is not JSON: {error}")))?;
    let Some(fields) = page.as_object() else {
        return Err(invalid("the reply is not a page object"));
    };
    if fields.contains_key("result") || fields.contains_key("error") {
        return Err(invalid(
            "the reply wraps the page in an envelope; this route answers it bare",
        ));
    }
    Ok(reply.to_vec())
}

pub(crate) fn decode_session_entries(session: &str, reply: &[u8]) -> Result<ReadPage, ClientError> {
    serde_json::from_slice(reply).map_err(|error| {
        if let Some(detail) = serde_json::from_slice(reply)
            .ok()
            .as_ref()
            .and_then(host_frame_refusal)
        {
            log_host_frame_refusal(session, ops::SESSION_ENTRIES, &detail);
        }
        ClientError::new(format!("session.entries answer: {error}"))
    })
}

pub(crate) fn decode_entry_notice(
    session: &str,
    body: &[u8],
    params: Value,
) -> Result<NoticeRequest, Refusal> {
    wire::params(params).inspect_err(|_| {
        if let Some(detail) = wire::decode(body)
            .ok()
            .and_then(|(_, params)| host_frame_refusal(&params))
        {
            log_host_frame_refusal(session, ops::COMPACTION_NOTICE, &detail);
        }
    })
}

fn log_host_frame_refusal(session: &str, method: &str, detail: &str) {
    tracing::warn!(
        %session,
        %method,
        %detail,
        "ck-mc: session: a runner method refused host-frame facts"
    );
}

/// On a failed page or notice, locate the entry the contract rejected. The
/// diagnostics never admit an entry the typed decoder refused.
fn host_frame_refusal(params: &Value) -> Option<String> {
    params.get("entries")?.as_array()?.iter().find_map(|entry| {
        entry
            .get("host_frame")
            .or_else(|| entry.get("host_frames"))?;
        let refusal = wire::params::<Entry>(entry.clone()).err()?;
        let field = refusal.detail.as_ref()?.get("field")?.as_str()?;
        if !field.starts_with("host_frame") && !refusal.message.starts_with("host_frame") {
            return None;
        }
        let mid = entry.get("mid")?.as_str()?;
        Some(format!("entry {mid:?}: {}", refusal.message))
    })
}

use crate::child_scopes::ChildScopes;
use crate::client::{Child, ClientError, RunnerClient};
use crate::module::{Module, ModuleError, PRE_USER_BUDGET};
use crate::pre_user::Addition;
use crate::route::{Project, Route};
use crate::routing::RouteError;
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};

/// How long ck-mc waits on one call to a runner.
const RUNNER_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The module's manifest with moves off ([`manifest_for`]).
pub fn manifest(module_id: &str) -> ModuleManifest {
    manifest_for(module_id, false)
}

/// The module's manifest: a tool provider, which is the role runners open
/// their compaction routes to, and its internal services. With
/// `agent_data` on it also declares the `agent-data` service and claims
/// `agent-data/v1`: Entorhinal finds participants in the catalog by the
/// claim, and the daemon opens a route only to a service the module
/// declares, so a participant needs both. With it off, neither is there.
pub fn manifest_for(module_id: &str, agent_data: bool) -> ModuleManifest {
    build_manifest(module_id, agent_data, subc_client_rs::launch_nonce_source)
}

/// Declare the same roles as registration without reading a launch nonce.
pub fn offline_manifest_for(module_id: &str, agent_data: bool) -> ModuleManifest {
    build_manifest(module_id, agent_data, || None)
}

// Automations admits program calls only for tools declared in the manifest.
// Use tool.catalog's full head schemas with smart notes enabled to cover every
// supported argument. Each call is still checked against the chat's own settings.
fn codemode_manifest_tools() -> impl Iterator<Item = Tool> {
    let mut config =
        crate::config::Config::from(crate::pass::Settings::default()).catalog_config(None);
    config.smart_notes_enabled = true;
    let mut catalog = crate::catalog::catalog_answer(
        &json!({"preset": "head", "params": {"tool_descs": "full", "compacting": true}}),
        &config,
    )
    .expect("the bundled head catalog renders");
    let Value::Array(tools) = catalog["tools"].take() else {
        unreachable!("the head catalog returns tools");
    };
    tools.into_iter().filter_map(|mut tool| {
        let name = tool["name"].as_str().expect("catalog tool name");
        if !crate::catalog::serves_codemode(name) {
            return None;
        }
        Some(Tool {
            name: name.to_owned(),
            description: tool["description"].as_str().map(str::to_owned),
            execution_mode: if tool["read_only"].as_bool() == Some(true) {
                ExecutionMode::Pure
            } else {
                ExecutionMode::Mutating
            },
            schema: tool["input_schema"].take(),
        })
    })
}

fn build_manifest(
    module_id: &str,
    agent_data: bool,
    nonce_source: impl FnOnce() -> Option<LaunchNonceSource>,
) -> ModuleManifest {
    let mut provides = vec![
        ProviderRole::ToolProvider {
            tools: std::iter::once(Tool {
                name: "ctx_reduce".into(),
                description: Some(format!(
                    "Drop tagged items you no longer need ({COMPACTION_PROVIDES})."
                )),
                execution_mode: ExecutionMode::Mutating,
                schema: json!({
                    "type": "object",
                    "properties": {"drop": {"type": "string"}},
                    "required": ["drop"],
                }),
            })
            .chain(codemode_manifest_tools())
            .collect(),
            identity_scope: vec![IdentityScope::Session],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        },
        ProviderRole::InternalService {
            service_id: crate::context_read::ROLE.0.into(),
            transport: subc_protocol::manifest::InternalTransport::Bulk,
            agent_facing: false,
            operations: crate::context_read::OPS
                .into_iter()
                .map(str::to_owned)
                .collect(),
        },
        ProviderRole::InternalService {
            service_id: crate::app_read::ROLE.0.into(),
            transport: subc_protocol::manifest::InternalTransport::Bulk,
            agent_facing: false,
            operations: app_methods().map(str::to_owned).collect(),
        },
    ];
    if agent_data {
        provides.push(ProviderRole::InternalService {
            service_id: cortexkit_role_agent_data::SERVICE_ID.into(),
            transport: subc_protocol::manifest::InternalTransport::Bulk,
            agent_facing: false,
            operations: cortexkit_role_agent_data::REQUIRED_OPS
                .iter()
                .map(|op| (*op).to_owned())
                .collect(),
        });
    }
    // Prefrontal checks and moves a chat to another harness through this
    // service; the daemon opens a route only to a service a module declares.
    provides.push(ProviderRole::InternalService {
        service_id: crate::harness_switch::SERVICE_ID.into(),
        transport: subc_protocol::manifest::InternalTransport::Bulk,
        agent_facing: false,
        operations: crate::harness_switch::OPS
            .into_iter()
            .map(str::to_owned)
            .collect(),
    });
    provides.push(ProviderRole::InternalService {
        service_id: crate::import::SERVICE_ID.into(),
        transport: subc_protocol::manifest::InternalTransport::Bulk,
        agent_facing: false,
        operations: crate::import::OPS.into_iter().map(str::to_owned).collect(),
    });
    // Entorhinal checks and prefetches every memory pack it installs through
    // this service, once the module claims the memory-pack consumer
    // capability below. Both go together: a claim without the service would
    // make Entorhinal refuse every memory-pack install.
    provides.push(ProviderRole::InternalService {
        service_id: crate::memory_profile::consumer::SERVICE_ID.into(),
        transport: subc_protocol::manifest::InternalTransport::Bulk,
        agent_facing: false,
        operations: crate::memory_profile::consumer::OPS
            .into_iter()
            .map(str::to_owned)
            .collect(),
    });
    // Callosum relays only management operations, so the reads used by
    // remote apps are also declared here as queries. Dispatch still checks
    // the caller's allowlist.
    // Basal's flows read docs proposals over the management surface, so the
    // flow operations are declared there too, as queries. Astrocyte reads
    // the attribution facts there ([`crate::attribution::read`]).
    provides.push(ProviderRole::ManagementSurface {
        operations: management_app_methods()
            .chain(cortexkit_role_user_commands::MODULE_OPS.iter().copied())
            .chain(
                crate::docs_proposals::flow::FLOW_ROUTE_METHODS
                    .iter()
                    .copied(),
            )
            .chain(std::iter::once(crate::attribution::read::METHOD))
            .chain(std::iter::once(cortexkit_restore::run::METHOD_RESTORE_HERE))
            .chain(std::iter::once(crate::module::chat_erase::METHOD))
            .map(|method| subc_protocol::manifest::ManagementOperation {
                name: method.into(),
                kind: if matches!(method, "commands.run" | crate::module::chat_erase::METHOD) {
                    subc_protocol::manifest::ManagementOperationKind::Mutate
                } else {
                    subc_protocol::manifest::ManagementOperationKind::Query
                },
                description: match method {
                    crate::docs_proposals::flow::EVENTS_GET => Some(
                        "Memory lists and documentation proposals addressed to this Fonso".into(),
                    ),
                    crate::docs_proposals::flow::STATE => Some(
                        "Whether a documentation proposal addressed to this Fonso is still pending"
                            .into(),
                    ),
                    crate::diagnostics_findings::OP => Some("Current Magic Context faults".into()),
                    _ => None,
                },
            })
            .collect(),
        config_schema: json!({ "type": "object" }),
        observability: Vec::new(),
        identity_scope: Vec::new(),
        concurrency: Concurrency::ModuleManaged,
    });
    let mut claims = vec![
        subc_protocol::peer::OBSERVED_PEER_CAPABILITY.to_owned(),
        subc_protocol::peer::OPERATOR_APP_CAPABILITY.to_owned(),
        "memory-pack/v1".to_owned(),
        // Entorhinal sends this module every memory-pack install to check
        // and prefetch, and admits its reads of pack bytes, by this claim.
        crate::memory_profile::consumer::CAPABILITY.to_owned(),
        crate::memory_profile::consumer::REPLACES_CAPABILITY.to_owned(),
        COMPACTION_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_OMITTED_PARTS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_ENTRY_SPEAKS_FOR_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_HOST_PARTS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_HOST_FRAME_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_HOST_FRAMES_PROVIDES.to_owned(),
        // The runner sends its signed floor (reasoning it strips after
        // a tool-set change) only to providers declaring this.
        cortexkit_role_compaction::COMPACTION_SIGNED_FLOOR_PROVIDES.to_owned(),
        // The runner closes messages in place, says how far, and hands a
        // move's list with only the messages in use, to providers declaring
        // this (`Index::note_sealed_through`, `move_in::list`).
        cortexkit_role_compaction::COMPACTION_SEALED_HISTORY_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_NOTES_TOKENS_PROVIDES.to_owned(),
        // Named readers honor the runner's caps and retry unanswered names.
        // The soft window-budget flag and ride cause are diagnostic only:
        // neither grants rebuild permission nor starts a summary.
        cortexkit_role_compaction::COMPACTION_LIMITS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_MEDIA_LIMITS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_RENDER_FAILED_PROVIDES.to_owned(),
        // The runner serves history whose part numbers it can't establish
        // (entries marked `numbers_unknown`, parts without `tag`) only to
        // providers declaring this. ck-mc keeps such entries as the same
        // messages, answers tag numbers the runner refuses with a tool
        // error, and cuts every view through that history once a summary
        // covers it (see `session::numbers_unknown`).
        cortexkit_role_compaction::COMPACTION_NUMBERS_UNKNOWN_PROVIDES.to_owned(),
        // The runner marks Setup, notices and rides with `statement_epoch`
        // and `statement_seq` only for providers declaring this (allowed from
        // contract 0.3.8 on), so ck-mc can drop a statement from a replaced
        // history and tell a notice that arrived late from newer runner
        // state (see `statement_order`).
        cortexkit_role_compaction::COMPACTION_STATEMENT_SEQ_PROVIDES.to_owned(),
        "mc-app-read/v1".to_owned(),
        "mc-context-read/v1".to_owned(),
        // Prefrontal releases a worker or reader chat only when `chat.erase`
        // accepts those chat classes, so their summaries never outlive the
        // chat. It reads this claim from the daemon catalog instead of
        // probing a mutating operation.
        crate::module::chat_erase::WORKERS_PROVIDES.to_owned(),
        crate::import::OLD_PROJECTS_PROVIDES.to_owned(),
        "doctor/v1".to_owned(),
        cortexkit_role_user_commands::PROVIDES.to_owned(),
        // Core finds tool providers and step-transform providers in
        // the daemon's module catalog by these claims, before it calls
        // `role.describe`. Without them core composes Magic Context
        // into no plan: no tools, no compaction, no `pre_user` hook.
        cortexkit_role_tool_provider::PROVIDES.to_owned(),
        cortexkit_role_tool_provider::STOP_SESSION_V1.to_owned(),
        subc_protocol::call_mode::CALL_MODES_CAPABILITY.to_owned(),
        step::PROVIDES.to_owned(),
        subc_protocol::scope::BIND_NO_PROJECT_CAPABILITY.to_owned(),
        subc_protocol::scope::SCOPE_WORKDIR_CAPABILITY.to_owned(),
        // A flow's route is stamped with its flow, and admitted only to the
        // declared flow operations: ck-mc never
        // treats a call from a flow as a call from the agent that owns it.
        subc_protocol::scope::FLOW_SCOPES_CAPABILITY.to_owned(),
    ];
    if agent_data {
        claims.push(cortexkit_role_agent_data::PROVIDES.to_owned());
    }
    let routing = serde_json::to_value(crate::routing::consumer_declarations())
        .expect("routing declarations are JSON");
    let serde_json::Value::Object(routing) = routing else {
        unreachable!("routing declarations serialize as an object")
    };
    // The name `ck setup`, `ck doctor`, `ck health` and the apps show for
    // this module. A rejected name leaves the field out rather than
    // stopping the module, the way a rejected build stamp leaves provenance
    // out below; the setter itself cannot then fail (None always sets).
    let display_name = match subc_protocol::manifest::validate_display_name(
        crate::MODULE_DISPLAY_NAME,
    ) {
        Ok(()) => Some(crate::MODULE_DISPLAY_NAME.to_owned()),
        Err(error) => {
            tracing::warn!(%error, "ck-mc: module display name rejected, sending no display name");
            None
        }
    };
    // Leave confirm_operations unset so the daemon requires the computer's
    // check for every permanent delete, even from a trusted app.
    ModuleManifest::builder(module_id, env!("CARGO_PKG_VERSION"))
        .display_name(display_name)
        .expect("the display name was validated just above")
        // Desktop Settings shows the project's name beneath the descriptive title.
        .module_name(Some("Magic Context".to_owned()))
        .expect("the fixed module name is valid plain text")
        // Lucide icon the apps show beside the module's name in Settings.
        .icon("brain-circuit")
        .expect("the fixed icon name is a valid Lucide name")
        // ck-mc serves through the SDK, which registers over the private
        // channel a daemon hands it at spawn and binds its outbound
        // connections with claims minted on that registration.
        .registration_channel(true)
        .hosts_third_party_code(false)
        .provides(provides)
        .consumes(vec![ConsumerRole::ServiceClient {
            of: vec![crate::spend::MODULE.to_owned()],
        }])
        // Callosum uses this hint to keep the subscription open rather than
        // treating it as a unary query.
        .operation_delivery(std::collections::BTreeMap::from([(
            "context.watch".to_owned(),
            OperationDelivery::WATCH,
        )]))
        .provider_declarations(Some(provider_declarations()))
        // Routing reads the consumers a module owns from its catalog entry,
        // so they stay known while the module is stopped.
        .role_declarations(std::collections::BTreeMap::from([(
            cortexkit_role_routing::ROLE_DECLARATIONS_KEY.to_owned(),
            routing,
        )]))
        // The daemon puts a scope's folder and project on a route's stamp
        // only for a provider that asks; they are where a session's project
        // comes from.
        .capabilities(Some(CapabilityDeclarations {
            provides: claims,
            requires: Vec::new(),
            must_never_reach: Vec::new(),
        }))
        // The events ck-mc publishes on the bus, with the headers a notice
        // carries ([`crate::bus`], [`crate::memory_changed`],
        // [`crate::attribution`]).
        .events(Some(vec![
            crate::docs_proposals::event_declaration(),
            crate::dreamer::tasks::keeper::daily_list::event_declaration(),
            crate::memory_changed::event_declaration(),
            crate::attribution::event_declaration(),
        ]))
        // The build's commit, from MC_BUILD_SHA at compile time. The daemon
        // shows it in module status, and placement checks it to prove the
        // running module is the placed build. A missing or malformed stamp
        // (a plain `cargo build`) leaves it out rather than stopping the
        // module.
        .provenance(
            match subc_protocol::manifest::build_provenance(option_env!("MC_BUILD_SHA"), None, None)
            {
                Ok(provenance) => Some(provenance.with_launch_nonce_source(nonce_source())),
                Err(error) => {
                    tracing::warn!(%error, "ck-mc: MC_BUILD_SHA rejected, build not declared");
                    None
                }
            },
        )
        .build()
}

#[cfg(test)]
type CapturedSynapse = Arc<std::sync::Mutex<Vec<(Vec<u8>, Duration)>>>;

#[cfg(test)]
type TestRunnerSend = dyn Fn(&SessionRef, Option<ScopeSelector>) -> Result<SendReply, subc_protocol::ErrorBody>
    + Send
    + Sync;

/// Calls a session's runner over its management surface. Connects on first
/// use.
pub struct SubcRunnerClient {
    /// The one connection to the daemon, shared with the vault reader
    /// ([`SubcRunnerClient::shared_consumer`]).
    consumer: SharedConsumer,
    /// The scopes ck-mc's summarizer children run under.
    child_scopes: Arc<ChildScopes>,
    runner_capabilities: Arc<crate::runner_capabilities::RunnerCapabilities>,
    routing_capabilities: crate::routing::Capabilities,
    /// The waits on summary and dreamer child runs, which the bus's run-end
    /// reader wakes ([`crate::bus::spawn_run_end_reader`]).
    run_ends: Arc<crate::run_ends::RunEnds>,
    #[cfg(test)]
    child_call_replies: std::collections::BTreeMap<&'static str, Value>,
    #[cfg(test)]
    pub(crate) test_runner_send: Option<Box<TestRunnerSend>>,
    #[cfg(test)]
    test_runner_entries: Option<(SessionRef, ReadPage)>,
    #[cfg(test)]
    captured_catalogs: Option<Arc<std::sync::Mutex<Vec<Vec<u8>>>>>,
    #[cfg(test)]
    captured_synapse: Option<CapturedSynapse>,
    #[cfg(test)]
    fleet_reply: Option<Mutex<Value>>,
    #[cfg(test)]
    test_entorhinal: Option<Arc<codemode_tests::TestEntorhinal>>,
}

/// ck-mc's connection to the daemon as a consumer, made on first use and
/// then kept. Cloning shares the one connection.
#[derive(Clone)]
pub struct SharedConsumer {
    connection_file: PathBuf,
    /// The options of every call to the Spending Tracker. Calls whose options
    /// are clones of each other share one route.
    spend: CallOptions,
    cell: Arc<OnceCell<Arc<SubcConsumer>>>,
    runtime: crate::dreamer::runtime::OnRuntime,
}

impl SharedConsumer {
    /// Opens nothing yet: see [`Self::get`].
    pub fn to(connection_file: PathBuf) -> Self {
        Self {
            connection_file,
            spend: CallOptions::default()
                .with_consumer_capability(crate::spend::LIMITS_KNOWN)
                .expect("a valid capability"),
            cell: Arc::new(OnceCell::new()),
            runtime: Default::default(),
        }
    }

    /// What the service knows about a run of `ck restore`. A service that is
    /// too old for it answers with an error.
    pub async fn restore_run(&self, run: String, limit: Duration) -> Result<Value, String> {
        let consumer = self.get().await?;
        consumer
            .restore_run(&run, limit)
            .await
            .map_err(|error| error.to_string())
    }

    #[doc(hidden)]
    pub fn start_spend_reports(&self, reporter: crate::spend::Reporter, db: PathBuf) {
        reporter.bind_budget(self.clone());
        tokio::spawn(reporter.clone().keep_limits(db.clone()));
        tokio::spawn(reporter.clone().refresh_catalog(self.clone(), db));
        tokio::spawn(reporter.drain(self.clone()));
    }

    async fn spend_call(
        &self,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, subc_client_rs::CallError> {
        let consumer = self
            .get()
            .await
            .map_err(|error| subc_client_rs::CallError::NotSent(error.into()))?;
        RunnerConsumer {
            consumer,
            runtime: &self.runtime,
        }
        .call(
            RouteTarget::ManagementSurface {
                module_id: crate::spend::MODULE.to_owned(),
            },
            BindIdentity::new("magic-context", "spend"),
            body,
            CallOptions {
                timeout,
                ..self.spend.clone()
            },
        )
        .await
    }

    /// The connection, made now if no caller has made it yet. Under a daemon
    /// that hands ck-mc a registration channel, call this only after ck-mc
    /// has registered (`serve_with_handle`): the connection is bound with a
    /// claim minted on that registration.
    pub async fn get(&self) -> Result<&Arc<SubcConsumer>, String> {
        if let Some(consumer) = self.cell.get() {
            return Ok(consumer);
        }
        let this = self.clone();
        self.runtime
            .run(async move {
                this.cell
                    .get_or_try_init(|| async {
                        SubcConsumer::connect(&this.connection_file, ConsumerOptions::default())
                            .await
                            .map(Arc::new)
                    })
                    .await
                    .map(|_| ())
            })
            .await
            .map_err(|error| format!("connect interrupted: {error}"))?
            .map_err(|error| format!("connect: {error:?}"))?;
        Ok(self.cell.get().expect("connected consumer"))
    }
}

#[async_trait]
impl crate::spend::Route for SharedConsumer {
    async fn push(&self, body: Vec<u8>) -> crate::spend::Delivery {
        use crate::spend::Delivery;
        match self.spend_call(body, crate::spend::PUSH_TIMEOUT).await {
            Ok(bytes) => Delivery::reply(&bytes),
            Err(error)
                if error
                    .established_refusal()
                    .is_some_and(|body| body.code == "malformed") =>
            {
                Delivery::Dropped("malformed")
            }
            Err(_) => Delivery::Retry,
        }
    }
}

#[async_trait]
impl crate::spend::BudgetRoute for SharedConsumer {
    async fn call(
        &self,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, crate::spend::RouteFailure> {
        use crate::spend::RouteFailure;
        self.spend_call(body, timeout).await.map_err(|error| {
            // Only the daemon's route-open refusal proves there is no tracker.
            // Installed but down is `target_unavailable` or `module_warming`.
            if matches!(error.not_sent_cause(), Some(subc_client_rs::NotSentCause::RouteOpenRefused { code })
                if code == subc_protocol::error_codes::UNKNOWN_MODULE)
                && error.never_forwarded() == Some(true)
            {
                RouteFailure::NotInstalled
            } else if let Some(what) = error
                .established_refusal()
                .and_then(|body| crate::spend::too_old(&body.code, body.detail.as_ref()))
            {
                RouteFailure::TooOld(what)
            } else {
                RouteFailure::Unavailable
            }
        })
    }

    async fn tracker(&self) -> Option<crate::spend::Tracker> {
        let provider = self
            .get()
            .await
            .ok()?
            .find_provider(crate::spend::PROVIDES_LIMITS_KNOWN)
            .await;
        tracker_of(provider.ok()?)
    }
}

/// Whether a tracker that says when no limit applies is installed, also while
/// it doesn't run. None when the service can't say.
fn tracker_of(provider: subc_client_rs::CapabilityProvider) -> Option<crate::spend::Tracker> {
    use subc_client_rs::CapabilityProvider;

    match provider {
        CapabilityProvider::Running(_) | CapabilityProvider::Away(_) => {
            Some(crate::spend::Tracker::Installed)
        }
        CapabilityProvider::NotOffered => Some(crate::spend::Tracker::Missing),
        _ => None,
    }
}

/// The SDK can reconnect inline on any call, registering a new socket and
/// spawning its reader and writer on the calling runtime. Keep those tasks
/// on the module runtime: the same connection carries lease ACKs.
struct RunnerConsumer<'a> {
    consumer: &'a Arc<SubcConsumer>,
    runtime: &'a crate::dreamer::runtime::OnRuntime,
}

impl RunnerConsumer<'_> {
    fn current_epoch(&self) -> u64 {
        self.consumer.current_epoch()
    }

    async fn on_wire<T, F>(
        &self,
        operation: impl FnOnce(Arc<SubcConsumer>) -> F,
    ) -> Result<T, subc_client_rs::CallError>
    where
        F: std::future::Future<Output = Result<T, subc_client_rs::CallError>> + Send + 'static,
        T: Send + 'static,
    {
        self.runtime
            .run(operation(Arc::clone(self.consumer)))
            .await
            .map_err(|error| subc_client_rs::CallError::OutcomeUnknown(Box::new(error)))?
    }

    async fn call(
        &self,
        target: RouteTarget,
        identity: BindIdentity,
        body: Vec<u8>,
        options: CallOptions,
    ) -> Result<Vec<u8>, subc_client_rs::CallError> {
        self.on_wire(|consumer| async move { consumer.call(target, identity, body, options).await })
            .await
    }
}

impl SubcRunnerClient {
    pub fn new(connection_file: PathBuf, child_scopes: Arc<ChildScopes>) -> Self {
        Self::over(SharedConsumer::to(connection_file), child_scopes)
    }

    /// A client on a connection that another part of ck-mc may have made already.
    pub fn over(consumer: SharedConsumer, child_scopes: Arc<ChildScopes>) -> Self {
        Self {
            consumer,
            child_scopes,
            runner_capabilities: Default::default(),
            routing_capabilities: Default::default(),
            run_ends: Arc::default(),
            #[cfg(test)]
            child_call_replies: Default::default(),
            #[cfg(test)]
            test_runner_send: None,
            #[cfg(test)]
            test_runner_entries: None,
            #[cfg(test)]
            captured_catalogs: None,
            #[cfg(test)]
            captured_synapse: None,
            #[cfg(test)]
            fleet_reply: None,
            #[cfg(test)]
            test_entorhinal: None,
        }
    }

    /// Bind the shared wire connection to the module's interactive runtime.
    pub fn on_current_runtime(mut self) -> Self {
        self.consumer.runtime = crate::dreamer::runtime::OnRuntime::current();
        self
    }

    /// The waits on this client's child runs, for the reader that wakes
    /// them.
    pub fn run_end_waits(&self) -> Arc<crate::run_ends::RunEnds> {
        Arc::clone(&self.run_ends)
    }

    /// This client's connection to the daemon, for another part of ck-mc to
    /// call over (the vault reader). It is the same connection: made once,
    /// by whichever side needs it first.
    pub fn shared_consumer(&self) -> SharedConsumer {
        self.consumer.clone()
    }

    fn child_capabilities(&self) -> Arc<crate::runner_capabilities::RunnerCapabilities> {
        // A Worker route can fail discovery without saying anything about the
        // runner's capabilities on an ordinary route.
        crate::child_scopes::LAB_WORKER_SCOPE
            .try_with(|scope| scope.capabilities.clone())
            .unwrap_or_else(|_| self.runner_capabilities.clone())
    }

    /// An llm-runner call on a child's route, opened under ck-mc's child
    /// scope for the parent's project folder. A daemon that restarted since
    /// the last sync answers `scope_not_synced`; the scope is synced again
    /// and the call made once more.
    async fn child_call<P: Serialize, A: DeserializeOwned>(
        &self,
        child: &Child,
        method: &str,
        params: &P,
    ) -> Result<A, ClientError> {
        self.child_call_guarded(child, method, params, None).await
    }

    /// The call itself lies on the heap. A summary or a nightly send makes a
    /// dozen of them, some while it answers for another, and each caller's
    /// future would otherwise hold room for all of its calls: a run of nested
    /// callers then took more of its thread's stack than there is.
    async fn child_call_guarded<P: Serialize, A: DeserializeOwned>(
        &self,
        child: &Child,
        method: &str,
        params: &P,
        check: Option<crate::client::DispatchCheck>,
    ) -> Result<A, ClientError> {
        Box::pin(self.child_call_unboxed(child, method, params, check)).await
    }

    async fn child_call_unboxed<P: Serialize, A: DeserializeOwned>(
        &self,
        child: &Child,
        method: &str,
        params: &P,
        check: Option<crate::client::DispatchCheck>,
    ) -> Result<A, ClientError> {
        let root = child.project_root.as_deref().ok_or_else(|| {
            ClientError::new(format!(
                "{method}: the session has no project folder, so its summarizer has no child scope"
            ))
        })?;
        let mut synced_again = false;
        loop {
            let scope = self
                .child_scopes
                .for_child(root)
                .await
                .map_err(|error| ClientError::new(format!("{method}: child scope: {error}")))?;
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
                Err(error) if !synced_again && error.message.contains("scope_not_synced") => {
                    self.child_scopes.forget_sync().await;
                    synced_again = true;
                }
                Err(error) => return Err(error),
                Ok(reply) => {
                    return cortexkit_role_llm_runner::wire::read_reply(&reply)
                        .map_err(|error| ClientError::new(format!("{method} answer: {error:?}")))
                }
            }
        }
    }

    /// Call the session's runner on the route for `role`, bound to the
    /// session, one route per role (compaction-runner for the view and entry
    /// ops, llm-runner for sends and runs). Compaction answers come bare
    /// (compaction contract W1.1); llm-runner wraps every answer as `{"result": …}`
    /// (llm-runner §1).
    async fn call<P: Serialize, A: DeserializeOwned>(
        &self,
        session: &SessionRef,
        role: (&str, &str),
        method: &str,
        params: &P,
    ) -> Result<A, ClientError> {
        let reply = self.call_raw(session, role, method, params, None).await?;
        if role == LLM_RUNNER_ROLE {
            return cortexkit_role_llm_runner::wire::read_reply(&reply)
                .map_err(|error| ClientError::new(format!("{method} answer: {error:?}")));
        }
        serde_json::from_slice(&reply)
            .map_err(|error| ClientError::new(format!("{method} answer: {error}")))
    }

    /// One call on the route to `session` for `role`: an unscoped route for
    /// the session's own calls, or one opened under `scope`. The route goes to
    /// the module's tool-provider surface for the tool-provider role and to
    /// its management surface for every other role.
    async fn call_raw<P: Serialize>(
        &self,
        session: &SessionRef,
        role: (&str, &str),
        method: &str,
        params: &P,
        scope: Option<ScopeSelector>,
    ) -> Result<Vec<u8>, ClientError> {
        self.call_raw_with_error(session, role, method, params, scope, call_error, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_raw_with_error<P: Serialize>(
        &self,
        session: &SessionRef,
        role: (&str, &str),
        method: &str,
        params: &P,
        scope: Option<ScopeSelector>,
        map_error: fn(&str, &subc_client_rs::CallError) -> ClientError,
        check: Option<crate::client::DispatchCheck>,
    ) -> Result<Vec<u8>, ClientError> {
        #[cfg(test)]
        if let Some(send) = self
            .test_runner_send
            .as_ref()
            .filter(|_| role == LLM_RUNNER_ROLE && method == ops::SESSION_SEND)
        {
            check_dispatch(check.as_ref())?;
            return send(session, scope)
                .map(|reply| serde_json::to_vec(&json!({"result": reply})).unwrap())
                .map_err(|error| map_error(method, &subc_client_rs::CallError::Module(error)));
        }
        #[cfg(test)]
        if let Some(catalogs) = self
            .captured_catalogs
            .as_ref()
            .filter(|_| role.0 == cortexkit_role_tool_provider::ROLE)
        {
            catalogs
                .lock()
                .unwrap()
                .push(request_body(role.0, method, params));
            return Ok(serde_json::to_vec(
                &cortexkit_role_tool_provider::catalog::CatalogAnswer::default(),
            )
            .unwrap());
        }
        let consumer = self.consumer().await.map_err(ClientError::new)?;
        let target = route_target(role.0, &session.runner);
        let options = CallOptions {
            timeout: RUNNER_CALL_TIMEOUT,
            role_versions: Some(std::collections::BTreeMap::from([(
                role.0.to_owned(),
                role.1.to_owned(),
            )])),
            ..CallOptions::default()
        };
        let identity = BindIdentity::new(session.harness.clone(), session.session.clone());
        let body = request_body(role.0, method, params);
        let reply = match scope {
            None => consumer.call(target, identity, body, options).await,
            Some(scope) => {
                return consumer
                    .on_wire(|consumer| async move {
                        let route = consumer
                            .open_route_scoped(target, identity, scope, options.clone())
                            .await?;
                        let Some(check) = check else {
                            return consumer.request(&route, body, options).await.map(Ok);
                        };
                        let deadline = tokio::time::Instant::now() + options.timeout;
                        let mut delay = Duration::from_millis(25);
                        loop {
                            if let Err(refusal) = check_dispatch(Some(&check)) {
                                return Ok(Err(refusal));
                            }
                            // The ordinary SDK request retries busy refusals
                            // internally. Keep those retries here so each
                            // dispatch rechecks the prepared input's authority.
                            let mut options = options.clone();
                            options.timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
                            let (_, reply) = consumer.request_cancellable_with_reply(&route, body.clone(), false, options);
                            match reply.await {
                                Err(error) if matches!(error.not_sent_cause(),
                                    Some(subc_client_rs::NotSentCause::DaemonRefusedBeforeForward { code }) if code == "route_busy")
                                    && tokio::time::Instant::now() + delay < deadline =>
                                {
                                    tokio::time::sleep(delay).await;
                                    delay = (delay * 2).min(Duration::from_secs(1));
                                }
                                reply => return reply.map(|answer| Ok(answer.into_body())),
                            }
                        }
                    })
                    .await
                    .map_err(|error| map_error(method, &error))?;
            }
        }
        .map_err(|error| map_error(method, &error))?;
        Ok(reply)
    }
}

fn check_dispatch(check: Option<&crate::client::DispatchCheck>) -> Result<(), ClientError> {
    if check.is_some_and(|check| !check()) {
        return Err(ClientError::refused(
            crate::client::INPUT_NOT_ADMITTED,
            "input authority changed",
        ));
    }
    Ok(())
}

/// A request's body as `role` frames it. A tool provider reads every
/// request, `tool.catalog` and `role.describe` included, as a tool call
/// `{name, arguments}`; AFT, the fleet's code-tools provider, answers the
/// `{method, params}` frame of the
/// other roles with `invalid_request` ("missing field `name`").
fn request_body<P: Serialize>(role: &str, method: &str, params: &P) -> Vec<u8> {
    if role == cortexkit_role_tool_provider::ROLE {
        serde_json::to_vec(&json!({"name": method, "arguments": params}))
            .expect("tool-call requests serialize")
    } else {
        wire::encode(method, params)
    }
}

/// The surface of `module_id` that serves `role`. A tool provider serves
/// `tool.catalog` on its tool-provider route; its management surface is for
/// its own first-party callers, and AFT refuses ck-mc there
/// (`route_refused`). Every other role ck-mc calls is served on the module's
/// management surface.
fn route_target(role: &str, module_id: &str) -> RouteTarget {
    if role == cortexkit_role_tool_provider::ROLE {
        RouteTarget::ToolProvider {
            module_id: module_id.to_owned(),
        }
    } else {
        RouteTarget::ManagementSurface {
            module_id: module_id.to_owned(),
        }
    }
}

impl SubcRunnerClient {
    /// The connection to the daemon, made on first use.
    async fn consumer(&self) -> Result<RunnerConsumer<'_>, String> {
        Ok(RunnerConsumer {
            consumer: self.consumer.get().await?,
            runtime: &self.consumer.runtime,
        })
    }

    async fn catalog_modules(&self) -> Result<Vec<subc_client_rs::CatalogEntry>, String> {
        let consumer = self.consumer().await?;
        let catalog = consumer
            .on_wire(|consumer| async move { consumer.catalog_list().await })
            .await
            .map_err(|error| format!("{error:?}"))?;
        Ok(catalog.modules)
    }

    /// The catalog's entry of one module, if it's listed.
    async fn catalog_module(
        &self,
        id: &'static str,
    ) -> Result<Vec<subc_client_rs::CatalogEntry>, String> {
        let consumer = self.consumer().await?;
        let catalog = consumer
            .on_wire(move |consumer| async move { consumer.catalog_snapshot(Some(id)).await })
            .await
            .map_err(|error| format!("{error:?}"))?;
        Ok(catalog.modules)
    }

    /// Runner discovery and Thalamus's import lists live on the management
    /// surface before the installed chat has a serving plan.
    pub(crate) async fn import_management(
        &self,
        runner: &str,
        method: &str,
        params: &Value,
    ) -> Result<Vec<u8>, ClientError> {
        let consumer = self.consumer().await.map_err(ClientError::new)?;
        consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: runner.to_owned(),
                },
                BindIdentity::new(MODULE_LEVEL_HARNESS, ""),
                wire::encode(method, params),
                CallOptions {
                    timeout: RUNNER_CALL_TIMEOUT,
                    ..CallOptions::default()
                },
            )
            .await
            .map_err(|error| call_error(method, &error))
    }

    async fn synapse_call_timed(
        &self,
        session: &SessionRef,
        module: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let body = wire::encode(method, &params);
        let options = CallOptions {
            timeout,
            ..CallOptions::default()
        };
        #[cfg(test)]
        if let Some(calls) = &self.captured_synapse {
            calls.lock().unwrap().push((body, options.timeout));
            return Ok(serde_json::json!({}));
        }
        let consumer = self
            .consumer()
            .await
            .map_err(|_| "missing_synapse".to_owned())?;
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: module.to_owned(),
                },
                BindIdentity::new("magic-context", session.session.clone()),
                body,
                options,
            )
            .await
            .map_err(|error| {
                // Route-open refusals are NotSent, not Module errors. Keep the
                // daemon's code so searches can remember an absent Synapse.
                if error
                    .route_open_refusal()
                    .is_some_and(|body| body.code == "unknown_module")
                {
                    "unknown_module".to_owned()
                } else if let Some(body) = error.established_refusal() {
                    body.code.clone()
                } else if matches!(error, subc_client_rs::CallError::OutcomeUnknown(_)) {
                    "deadline_exceeded".to_owned()
                } else {
                    "missing_synapse".to_owned()
                }
            })?;
        serde_json::from_slice(&reply).map_err(|_| "validation".to_owned())
    }

    async fn routing_provider(&self) -> Result<(RunnerConsumer<'_>, String), RouteError> {
        let unavailable = |message: String| RouteError {
            code: "routing_unavailable".into(),
            message,
            detail: None,
        };
        let consumer = self.consumer().await.map_err(unavailable)?;
        let providers = consumer
            .on_wire(|consumer| async move {
                consumer.resolve_providers(crate::routing::CAPABILITY).await
            })
            .await
            .map_err(|error| unavailable(format!("{error:?}")))?;
        let module_id = match providers.as_slice() {
            [] => return Err(unavailable("no module provides routing/v1".into())),
            [one] => one.clone(),
            many => {
                return Err(RouteError {
                    code: "routing_ambiguous".into(),
                    message: format!(
                        "routing/v1 has {} providers: {}",
                        many.len(),
                        many.join(", ")
                    ),
                    detail: None,
                })
            }
        };
        Ok((consumer, module_id))
    }

    /// One call to the routing provider the catalog lists. Its answer is
    /// `{"result": <answer>}`; a refusal is `{code, message, detail}`.
    async fn route_call<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<Value, RouteError> {
        let (consumer, module_id) = self.routing_provider().await?;
        Self::route_call_on(&consumer, &module_id, method, params).await
    }

    async fn route_call_on<P: Serialize, A: DeserializeOwned>(
        consumer: &RunnerConsumer<'_>,
        module_id: &str,
        method: &str,
        params: &P,
    ) -> Result<A, RouteError> {
        let unavailable = |message: String| RouteError {
            code: "routing_unavailable".into(),
            message,
            detail: None,
        };
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: module_id.to_owned(),
                },
                // An unscoped select is attributed to ck-mc itself.
                BindIdentity::new("magic-context", "routing"),
                wire::encode(method, params),
                CallOptions {
                    timeout: RUNNER_CALL_TIMEOUT,
                    ..CallOptions::default()
                },
            )
            .await
            .map_err(|error| match error.established_refusal() {
                // The provider's own refusal, by its code (`no_route`, ...).
                Some(body) => RouteError {
                    code: body.code.clone(),
                    message: body.message.clone(),
                    detail: body.detail.clone(),
                },
                None => unavailable(format!("{method}: {error:?}")),
            })?;
        crate::routing::read_answer(method, &reply)
    }
}

impl crate::routing::Router for SubcRunnerClient {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, RouteError> {
        let (consumer, module_id) = self.routing_provider().await?;
        // Discovery and selection must use the same provider: runner features
        // cannot authorize optional fields on routing's separate role.
        let request = self
            .routing_capabilities
            .select_request(
                &module_id,
                consumer.current_epoch(),
                request,
                Self::route_call_on(&consumer, &module_id, "role.describe", &json!({})),
            )
            .await;
        Self::route_call_on(&consumer, &module_id, "route.select", &request).await
    }

    async fn report(&self, request: ReportRequest) {
        if let Err(error) = self.report_answer(request).await {
            tracing::warn!(%error, "ck-mc: route.report failed");
        }
    }

    async fn report_answer(&self, request: ReportRequest) -> Result<(), RouteError> {
        self.route_call("route.report", &request).await.map(drop)
    }
}

impl RunnerClient for SubcRunnerClient {
    fn runner_setup(&self, runner: &str) {
        self.runner_capabilities.forget(runner);
    }

    fn run_ends(&self) -> Option<&crate::run_ends::RunEnds> {
        Some(&self.run_ends)
    }

    async fn notice_keep(&self, session: &SessionRef) -> bool {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.runner_capabilities
            .notice_keep(
                &declarer(session),
                epoch,
                self.call(session, LLM_RUNNER_ROLE, "role.describe", &json!({})),
            )
            .await
    }

    async fn turn_system_cleared(&self, session: &SessionRef) -> bool {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.runner_capabilities
            .turn_system_cleared(
                &declarer(session),
                epoch,
                self.call(session, LLM_RUNNER_ROLE, "role.describe", &json!({})),
            )
            .await
    }

    async fn send_status_available(&self, session: &SessionRef) -> Option<bool> {
        let epoch = self.consumer().await.ok()?.current_epoch();
        self.runner_capabilities
            .send_status(
                &declarer(session),
                epoch,
                self.call(session, LLM_RUNNER_ROLE, "role.describe", &json!({})),
            )
            .await
    }

    fn runner_connection_epoch(&self) -> u64 {
        self.consumer
            .cell
            .get()
            .map_or(0, |consumer| consumer.current_epoch())
    }

    async fn clock_note_delivery(
        &self,
        session: &SessionRef,
    ) -> Option<Vec<cortexkit_role_llm_runner::delivery_order::Mode>> {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.runner_capabilities
            .clock_note_delivery(
                &declarer(session),
                epoch,
                self.call(session, LLM_RUNNER_ROLE, "role.describe", &json!({})),
            )
            .await
    }

    async fn child_cache_policy(&self, child: &Child) -> bool {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.child_capabilities()
            .cache_policy(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await
    }

    async fn child_session_class(&self, child: &Child) -> bool {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.child_capabilities()
            .session_class(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await
    }

    async fn child_on_spend_limit(&self, child: &Child) -> bool {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.child_capabilities()
            .on_spend_limit(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await
    }

    async fn child_temperature(&self, child: &Child) -> bool {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.child_capabilities()
            .temperature(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await
    }

    async fn child_plans(&self, child: &Child) -> bool {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.child_capabilities()
            .plans(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await
    }

    async fn end_worker_scope(
        &self,
        scope: &crate::child_scopes::WorkerScope,
    ) -> Result<(), ClientError> {
        self.child_scopes
            .end_worker_scope(scope)
            .await
            .map_err(|error| ClientError::refused(error.code, error.message))
    }

    async fn child_session_retention(
        &self,
        child: &Child,
    ) -> Option<crate::runner_capabilities::SessionRetention> {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.child_capabilities()
            .session_retention(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await
    }

    async fn tool_providers(&self) -> Result<Vec<String>, ClientError> {
        self.ready_participants(cortexkit_role_tool_provider::PROVIDES)
            .await
            .map_err(ClientError::new)
    }

    async fn tool_provider_catalog(
        &self,
    ) -> Result<Vec<subc_client_rs::CatalogEntry>, ClientError> {
        self.catalog_modules().await.map_err(ClientError::new)
    }

    async fn provider_describe(
        &self,
        child: &Child,
        provider: &str,
    ) -> Result<cortexkit_role_tool_provider::describe::RoleDescribe, ClientError> {
        self.describe_provider(child, provider).await
    }

    async fn tool_catalog(
        &self,
        child: &Child,
        provider: &str,
        request: &cortexkit_role_tool_provider::catalog::CatalogRequest,
    ) -> Result<cortexkit_role_tool_provider::catalog::CatalogAnswer, ClientError> {
        self.fetch_catalog(child, provider, request, call_error)
            .await
    }

    async fn lab_tool_catalog(
        &self,
        child: &Child,
        provider: &str,
        request: &cortexkit_role_tool_provider::catalog::CatalogRequest,
    ) -> Result<cortexkit_role_tool_provider::catalog::CatalogAnswer, ClientError> {
        let map_error = if request.params.contains_key("default_root") {
            default_root_catalog_error
        } else {
            call_error
        };
        self.fetch_catalog(child, provider, request, map_error)
            .await
    }

    async fn read(
        &self,
        session: &SessionRef,
        request: ReadRequest,
    ) -> Result<ReadPage, ClientError> {
        #[cfg(test)]
        if let Some((key, page)) = &self.test_runner_entries {
            if session == key {
                return Ok(page.clone());
            }
        }
        let reply = self
            .call_raw(
                session,
                COMPACTION_RUNNER_ROLE,
                ops::SESSION_ENTRIES,
                &request,
                None,
            )
            .await?;
        decode_session_entries(&session.session, &reply)
    }

    /// On the chat's own `compaction-runner` route, exactly as
    /// `session.entries`: the runner admits the call for the Magic Context
    /// module its plan names for that chat. Each page has the runner call
    /// timeout (30 s). The reply body is the page itself, bare, by the
    /// route's wire rule (W1.1 of `cortexkit-role-compaction`).
    async fn harness_move_list_page(
        &self,
        session: &SessionRef,
        request: Value,
    ) -> Result<Vec<u8>, ClientError> {
        let reply = self
            .call_raw(
                session,
                COMPACTION_RUNNER_ROLE,
                crate::harness_switch::list::LIST_PAGE,
                &request,
                None,
            )
            .await?;
        decode_list_page(&reply)
    }

    async fn apply_view(
        &self,
        session: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.call(
            session,
            COMPACTION_RUNNER_ROLE,
            ops::SESSION_APPLY_VIEW,
            &request,
        )
        .await
    }

    async fn applied_view(&self, session: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        self.call(
            session,
            COMPACTION_RUNNER_ROLE,
            ops::SESSION_APPLIED_VIEW,
            &AppliedViewRequest::new(),
        )
        .await
    }

    async fn send(
        &self,
        session: &SessionRef,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        self.call(session, LLM_RUNNER_ROLE, ops::SESSION_SEND, &request)
            .await
    }

    async fn send_status(
        &self,
        session: &SessionRef,
        request: SendStatusRequest,
    ) -> Result<SendStatusReply, ClientError> {
        self.call(
            session,
            LLM_RUNNER_ROLE,
            cortexkit_role_llm_runner::ops::SESSION_SEND_STATUS,
            &request,
        )
        .await
    }

    async fn retract_own_send(
        &self,
        session: &SessionRef,
        request: cortexkit_role_llm_runner::retract::RetractRequest,
    ) -> Result<cortexkit_role_llm_runner::retract::RetractReply, ClientError> {
        self.call(
            session,
            LLM_RUNNER_ROLE,
            cortexkit_role_llm_runner::ops::SESSION_RETRACT,
            &request,
        )
        .await
    }

    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        self.child_call(child, ops::SESSION_SEND, &request).await
    }

    async fn send_child_guarded(
        &self,
        child: &Child,
        request: SendRequest,
        check: crate::client::DispatchCheck,
    ) -> Result<SendReply, ClientError> {
        self.child_call_guarded(child, ops::SESSION_SEND, &request, Some(check))
            .await
    }

    async fn child_send_status(
        &self,
        child: &Child,
        request: SendStatusRequest,
    ) -> Option<Result<SendStatusReply, ClientError>> {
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
            Some(true) => Some(
                self.child_call(
                    child,
                    cortexkit_role_llm_runner::ops::SESSION_SEND_STATUS,
                    &request,
                )
                .await,
            ),
        }
    }

    async fn child_result(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        self.child_call(child, ops::RUN_RESULT, &request).await
    }

    async fn child_tool_calls_available(&self, child: &Child) -> bool {
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        self.child_capabilities()
            .run_tool_calls(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await
    }

    async fn child_tool_calls(
        &self,
        child: &Child,
        request: cortexkit_role_llm_runner::tool_calls::ToolCallsRequest,
    ) -> Result<cortexkit_role_llm_runner::tool_calls::ToolCallsPage, ClientError> {
        self.child_call(
            child,
            cortexkit_role_llm_runner::ops::RUN_TOOL_CALLS,
            &request,
        )
        .await
    }

    async fn child_status(
        &self,
        child: &Child,
        request: RunStatusRequest,
    ) -> Result<RunStatus, ClientError> {
        self.child_call(child, cortexkit_role_llm_runner::ops::RUN_STATUS, &request)
            .await
    }

    async fn cancel_child_run(&self, child: &Child, run_id: &str) -> Result<bool, ClientError> {
        self.cancel_child_run_outcome(child, run_id)
            .await
            .map(|outcome| matches!(outcome, crate::client::ChildCancel::Accepted))
    }

    async fn cancel_child_run_outcome(
        &self,
        child: &Child,
        run_id: &str,
    ) -> Result<crate::client::ChildCancel, ClientError> {
        use crate::client::ChildCancel;
        use cortexkit_role_llm_runner::run::{RunCancelReply, RunCancelRequest};
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        let declared = self
            .child_capabilities()
            .run_cancel(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await;
        if !declared {
            return Ok(ChildCancel::Refused);
        }
        let request = RunCancelRequest::new(run_id);
        let reply: RunCancelReply = self
            .child_call(child, cortexkit_role_llm_runner::ops::RUN_CANCEL, &request)
            .await?;
        Ok(match reply {
            RunCancelReply::Ack => ChildCancel::Accepted,
            RunCancelReply::NotActive => ChildCancel::NotActive,
            _ => ChildCancel::Refused,
        })
    }

    async fn retract_child_send(
        &self,
        child: &Child,
        submission_id: &str,
    ) -> Result<crate::client::ChildRetract, ClientError> {
        use crate::client::ChildRetract;
        use cortexkit_role_llm_runner::retract::{RetractReply, RetractRequest};
        let epoch = match self.consumer().await {
            Ok(consumer) => consumer.current_epoch(),
            Err(_) => 0,
        };
        if !self
            .child_capabilities()
            .retract(
                &declarer(&child.session),
                epoch,
                self.child_call(child, "role.describe", &json!({})),
            )
            .await
        {
            return Ok(ChildRetract::NotPending);
        }
        let reply: RetractReply = self
            .child_call(
                child,
                cortexkit_role_llm_runner::ops::SESSION_RETRACT,
                &RetractRequest::new(submission_id),
            )
            .await?;
        Ok(match reply {
            RetractReply::Retracted => ChildRetract::Retracted,
            RetractReply::AlreadyStarted => ChildRetract::AlreadyStarted,
            _ => ChildRetract::NotPending,
        })
    }

    async fn report_child_usage(&self, request: cortexkit_role_routing::report::ReportRequest) {
        crate::routing::Router::report(self, request).await;
    }

    /// Synapse admits any principal on its management surface and reads no
    /// project from the bind, so the route is opened unscoped, bound to the
    /// `magic-context` harness and the session the search is for. `module`
    /// is the local `synapse` or a remote one Callosum re-exports
    /// (`fed:<fingerprint>:synapse`); only that module is called.
    async fn synapse_call(
        &self,
        session: &SessionRef,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.synapse_call_timed(
            session,
            module,
            method,
            params,
            crate::search::rerank::SYNAPSE_DEADLINE,
        )
        .await
    }

    async fn synapse_lab_call(
        &self,
        session: &SessionRef,
        module: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.synapse_call_timed(session, module, method, params, timeout)
            .await
    }

    /// As [`Self::synapse_call`], but bound to a fixed `embedding` session of
    /// the `magic-context` harness, since upkeep embeds outside any session,
    /// and given `timeout`. A module refusal keeps its code and the
    /// `retry_after_ms` its detail carries.
    async fn synapse_embedding_call(
        &self,
        module: &str,
        method: &str,
        params: Value,
        timeout: std::time::Duration,
    ) -> Result<Value, crate::embedding::synapse::Refusal> {
        use crate::embedding::synapse::Refusal;
        let consumer = self
            .consumer()
            .await
            .map_err(|_| Refusal::new("missing_synapse"))?;
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: module.to_owned(),
                },
                BindIdentity::new("magic-context", "embedding".to_owned()),
                wire::encode(method, &params),
                CallOptions {
                    timeout,
                    ..CallOptions::default()
                },
            )
            .await
            .map_err(|error| {
                if error
                    .route_open_refusal()
                    .is_some_and(|body| body.code == "unknown_module")
                {
                    Refusal::new("unknown_module")
                } else if let Some(body) = error.established_refusal() {
                    Refusal::from_detail(body.code.clone(), body.detail.as_ref())
                } else if matches!(error, subc_client_rs::CallError::OutcomeUnknown(_)) {
                    Refusal::new("deadline_exceeded")
                } else {
                    Refusal::new("missing_synapse")
                }
            })?;
        serde_json::from_slice(&reply).map_err(|_| Refusal::new("validation"))
    }

    /// On Entorhinal's management surface, bound to the session's own
    /// identity, as Entorhinal attributes a context read to the session that
    /// asks. The caller bounds the wait.
    async fn entorhinal_call(
        &self,
        session: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        #[cfg(test)]
        if let Some(test) = &self.test_entorhinal {
            return test.call(body).await;
        }
        #[cfg(test)]
        if let Some(reply) = &self.fleet_reply {
            assert_eq!(
                session,
                &SessionRef::new(crate::MODULE_ID, "magic-context", "docs-proposal")
            );
            assert_eq!(body, br#"{"method":"agent.fleet_identity","params":{}}"#);
            return Some(Ok(serde_json::to_vec(&*reply.lock().unwrap()).unwrap()));
        }
        let consumer = self.consumer().await.ok()?;
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: "entorhinal".to_owned(),
                },
                BindIdentity::new(session.harness.clone(), session.session.clone()),
                body,
                CallOptions {
                    timeout: crate::memory_context::DEADLINE,
                    ..CallOptions::default()
                },
            )
            .await;
        match reply {
            Ok(bytes) => Some(Ok(bytes)),
            Err(error) => error.established_refusal().map(|body| {
                Err(crate::client::EntorhinalRefusal {
                    code: body.code.clone(),
                    message: body.message.clone(),
                    detail: body.detail.clone(),
                })
            }),
        }
    }

    /// On Entorhinal's management surface under this module's own principal
    /// (`reserved:magic-context`): Entorhinal admits a catalog read by that
    /// caller and the catalog consumer capability the module declares, so
    /// the bind identity grants nothing and only says what the call is for.
    async fn catalog_call(
        &self,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        let consumer = self.consumer().await.ok()?;
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: "entorhinal".to_owned(),
                },
                BindIdentity::new("magic-context", "catalog"),
                body,
                CallOptions {
                    timeout: crate::memory_profile::READ_DEADLINE,
                    ..CallOptions::default()
                },
            )
            .await;
        match reply {
            Ok(bytes) => Some(Ok(bytes)),
            Err(error) => error.established_refusal().map(|body| {
                Err(crate::client::EntorhinalRefusal {
                    code: body.code.clone(),
                    message: body.message.clone(),
                    detail: body.detail.clone(),
                })
            }),
        }
    }

    /// The modules in the daemon's catalog that claim `capability` and are
    /// ready and nonce-verified. `resolve_providers` matches the claim
    /// alone, and would list a module the daemon would not open a route to.
    async fn ready_participants(&self, capability: &str) -> Result<Vec<String>, String> {
        let modules = if capability == cortexkit_role_agent_data::PROVIDES {
            // Entorhinal asks `describe` several times a minute, and the whole
            // catalog is half a megabyte. Only the modules that own a kind of
            // session matter there, so only their entries are read.
            let mut modules = Vec::new();
            for owner in crate::agent_data::resolve::owners() {
                modules.extend(self.catalog_module(owner).await?);
            }
            modules
        } else {
            self.catalog_modules().await?
        };
        Ok(crate::agent_data::service::ready_participants(
            &modules, capability,
        ))
    }

    /// On Engram's session door, which keeps one stream per caller and
    /// session: it derives the stream from the route's attested caller,
    /// ck-mc's own principal, so the bind identity names no session.
    async fn door_call(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, crate::client::DoorRefusal> {
        use crate::client::DoorRefusal;
        let consumer = self.consumer().await.map_err(DoorRefusal::unavailable)?;
        let reply = consumer
            .call(
                // Named, not resolved by capability as the other providers
                // here are: Engram declares no capability for its session
                // door, and `engram` is a reserved module id the daemon
                // verifies by launch nonce, so no other process can answer
                // under it.
                RouteTarget::InternalService {
                    module_id: "engram".to_owned(),
                    service_id: "session-door".to_owned(),
                },
                // Chosen by ck-mc and never attested, so it grants nothing:
                // the door decides by the route's attested caller alone.
                BindIdentity::new("agent-data", "agent-data"),
                wire::encode(method, &params),
                CallOptions {
                    timeout: deadline,
                    ..CallOptions::default()
                },
            )
            .await
            .map_err(|error| match error.established_refusal() {
                Some(body) => DoorRefusal {
                    code: body.code.clone(),
                    message: body.message.clone(),
                    detail: body.detail.clone(),
                },
                None => DoorRefusal::unavailable(format!("{method}: {error:?}")),
            })?;
        let value: Value = serde_json::from_slice(&reply).map_err(|error| {
            DoorRefusal::unavailable(format!("{method} answer is not JSON: {error}"))
        })?;
        engram_result(value)
            .map_err(|_| DoorRefusal::unavailable(format!("{method} answer has no result")))
    }

    /// On the management surface of core (`prefrontal`).
    /// Core admits the call by the route's attested caller, this module's
    /// own principal (`reserved:magic-context`), so the bind identity grants
    /// nothing and only says what the call is for.
    async fn core_call(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, crate::client::CoreRefusal> {
        use crate::client::CoreRefusal;
        let consumer = self.consumer().await.map_err(CoreRefusal::unavailable)?;
        let consumer = &consumer;
        let params = &params;
        crate::prefrontal::call(|module_id| async move {
            let reply = consumer
                .call(
                    RouteTarget::ManagementSurface {
                        module_id: module_id.to_owned(),
                    },
                    BindIdentity::new("magic-context", "dreamer"),
                    wire::encode(method, params),
                    CallOptions {
                        timeout: deadline,
                        ..CallOptions::default()
                    },
                )
                .await;
            core_attempt(method, reply)
        })
        .await
    }

    fn door_stream(&self) -> String {
        format!("reserved:{}", self.child_scopes.module_id())
    }

    fn role_leases(&self) -> Arc<dyn crate::dreamer::lease::RoleLeases> {
        Arc::new(EntorhinalLeases {
            consumer: self.consumer.clone(),
        })
    }
}

/// How long opening a lease watch's route and sending its request may take.
#[cfg(test)]
mod synapse_timing_tests {
    use super::*;
    use crate::search::rerank::{self, Pinned};

    #[tokio::test]
    async fn agent_search_score_request_and_transport_timeout_are_pinned() {
        let mut client = SubcRunnerClient::new(
            PathBuf::new(),
            Arc::new(ChildScopes::new("test-synapse-timing")),
        );
        let calls: CapturedSynapse = Arc::default();
        client.captured_synapse = Some(calls.clone());
        let session = SessionRef::new("mock", "mock", "agent-search");
        // The pin comes from a listing, as in production: its lane is private.
        let pin: Pinned = rerank::pin(serde_json::json!({"result": {"table_epoch": 7, "models": [{
            "model_id": "gte-reranker-modernbert-base-metal",
            "default_for_task": "rerank",
            "serving_admission": "enabled",
            "fingerprints": ["f".repeat(64)],
        }]}}))
        .unwrap()
        .expect("the listing admits the Metal lane");
        let params =
            rerank::score_request(&pin, "Why did the queue stop?", &["A candidate.".into()]);
        let expected = br#"{"allow_equivalent":false,"candidates":["A candidate."],"deadline_ms":1500,"max_queue_ms":100,"model":"gte-reranker-modernbert-base-metal","query":"Why did the queue stop?","required_fingerprint":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}"#;
        assert_eq!(serde_json::to_vec(&params).unwrap(), expected);
        client
            .synapse_call(&session, "synapse", "rerank.score", params.clone())
            .await
            .unwrap();
        let lab_budget = Duration::from_millis(2345);
        client
            .synapse_lab_call(
                &session,
                "synapse",
                "rerank.score",
                params.clone(),
                lab_budget,
            )
            .await
            .unwrap();
        let body = wire::encode("rerank.score", &params);
        assert_eq!(
            *calls.lock().unwrap(),
            [(body.clone(), rerank::SYNAPSE_DEADLINE), (body, lab_budget)]
        );
        assert_eq!(rerank::SYNAPSE_DEADLINE, Duration::from_millis(1500));
    }
}

const LEASE_OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// The dreamer's role leases ([`crate::dreamer::lease`]) on Entorhinal's
/// management surface. The route is unscoped, so the daemon attests it as
/// this module's own principal (`reserved:magic-context`), the only one
/// Entorhinal admits for a `dreamer.*` role; a route of a session or a
/// flow is never a candidate. Entorhinal takes a watch's acknowledgements
/// and yields only on the route that opened the watch, so each watch keeps
/// its route's handle and sends them on it.
struct EntorhinalLeases {
    consumer: SharedConsumer,
}

#[async_trait::async_trait]
impl crate::dreamer::lease::RoleLeases for EntorhinalLeases {
    async fn watch(
        &self,
        role: &str,
    ) -> Result<crate::dreamer::lease::Watch, crate::dreamer::lease::LeaseError> {
        use crate::dreamer::lease::LeaseError;
        let consumer = Arc::clone(self.consumer.get().await.map_err(LeaseError::unavailable)?);
        let route = consumer
            .open_route(
                RouteTarget::ManagementSurface {
                    module_id: "entorhinal".to_owned(),
                },
                // Grants nothing: Entorhinal admits the lease by the route's
                // attested caller. It keeps these routes apart from the
                // module's other Entorhinal reads.
                BindIdentity::new("magic-context", "dreamer-lease"),
                CallOptions {
                    timeout: LEASE_OPEN_TIMEOUT,
                    ..CallOptions::default()
                },
            )
            .await
            .map_err(|error| lease_error(&error))?;
        let subscription = consumer
            .subscribe_route(
                &route,
                crate::dreamer::lease::watch_request(role),
                subc_client_rs::SubscribeOptions {
                    route_open_timeout: LEASE_OPEN_TIMEOUT,
                    ..subc_client_rs::SubscribeOptions::default()
                },
            )
            .await
            .map_err(|error| lease_error(&error))?;
        Ok(crate::dreamer::lease::Watch {
            notices: Box::new(EntorhinalNotices {
                subscription,
                ended: false,
            }),
            route: Arc::new(EntorhinalLeaseRoute {
                consumer,
                route,
                role: role.to_owned(),
            }),
        })
    }
}

/// A refusal or failure of a lease request, with Entorhinal's code when it
/// refused.
fn lease_error(error: &subc_client_rs::CallError) -> crate::dreamer::lease::LeaseError {
    match error.established_refusal() {
        Some(body) => crate::dreamer::lease::LeaseError {
            code: body.code.clone(),
            message: body.message.clone(),
        },
        None => crate::dreamer::lease::LeaseError::unavailable(format!("{error:?}")),
    }
}

/// The notices of one open `role.lease` watch. Dropping the subscription
/// cancels the held request, which closes the watch and releases the role.
struct EntorhinalNotices {
    subscription: subc_client_rs::Subscription,
    ended: bool,
}

#[async_trait::async_trait]
impl crate::dreamer::lease::Notices for EntorhinalNotices {
    async fn next(
        &mut self,
    ) -> Option<Result<crate::dreamer::lease::Notice, crate::dreamer::lease::LeaseError>> {
        use crate::dreamer::lease::LeaseError;
        if self.ended {
            return None;
        }
        if let Some(bytes) = self.subscription.events().recv().await {
            return Some(crate::dreamer::lease::decode_notice(&bytes));
        }
        self.ended = true;
        let end = self.subscription.ended().await;
        if let Some(body) = end.established_refusal() {
            return Some(Err(LeaseError {
                code: body.code.clone(),
                message: body.message.clone(),
            }));
        }
        match end {
            subc_client_rs::SubscriptionEnd::Response(_)
            | subc_client_rs::SubscriptionEnd::StreamEnd
            | subc_client_rs::SubscriptionEnd::Cancelled => None,
            other => Some(Err(LeaseError::unavailable(format!(
                "the watch ended: {other:?}"
            )))),
        }
    }
}

/// The route one `role.lease` watch was opened on, for its
/// acknowledgements and yields.
struct EntorhinalLeaseRoute {
    consumer: Arc<SubcConsumer>,
    route: subc_client_rs::RouteHandle,
    role: String,
}

impl EntorhinalLeaseRoute {
    async fn request(
        &self,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, crate::dreamer::lease::LeaseError> {
        self.consumer
            .request(
                &self.route,
                body,
                CallOptions {
                    timeout,
                    ..CallOptions::default()
                },
            )
            .await
            .map_err(|error| lease_error(&error))
    }
}

#[async_trait::async_trait]
impl crate::dreamer::lease::LeaseRoute for EntorhinalLeaseRoute {
    async fn ack(&self, seq: u64) -> Result<(), crate::dreamer::lease::LeaseError> {
        let reply = self
            .request(
                crate::dreamer::lease::ack_request(&self.role, seq),
                crate::dreamer::lease::ACK_DEADLINE,
            )
            .await?;
        crate::dreamer::lease::decode_ack(&reply)
    }

    async fn yield_role(&self, gen: u64) -> Result<bool, crate::dreamer::lease::LeaseError> {
        let reply = self
            .request(
                crate::dreamer::lease::yield_request(&self.role, gen),
                crate::dreamer::lease::YIELD_DEADLINE,
            )
            .await?;
        crate::dreamer::lease::decode_yield(&reply)
    }
}

/// Engram answers a session-door call as `{"result": <answer>}`; a
/// refusal arrives as an error frame instead.
fn engram_result(mut value: Value) -> Result<Value, String> {
    match value
        .as_object_mut()
        .and_then(|object| object.remove("result"))
    {
        Some(result) => Ok(result),
        None => Err("malformed_reply".to_owned()),
    }
}

/// Decode a call to core's management surface. A refusal core sends keeps
/// its code, including `unknown_module`.
fn core_attempt(
    method: &str,
    reply: Result<Vec<u8>, subc_client_rs::CallError>,
) -> crate::prefrontal::Attempt {
    use crate::client::CoreRefusal;
    use crate::prefrontal::Attempt;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error)
            if matches!(
                error
                    .route_open_refusal()
                    .map(|refusal| refusal.code.as_str()),
                Some("unknown_module")
            ) =>
        {
            return Attempt::NotInstalled
        }
        Err(error) => {
            return Attempt::Settled(Err(match error.established_refusal() {
                Some(body) => CoreRefusal {
                    code: body.code.clone(),
                    message: body.message.clone(),
                    detail: body.detail.clone(),
                },
                None => CoreRefusal::unavailable(format!("{method}: {error:?}")),
            }))
        }
    };
    Attempt::Settled(
        serde_json::from_slice(&reply).map_err(|error| {
            CoreRefusal::unavailable(format!("{method} answer is not JSON: {error}"))
        }),
    )
}

#[cfg(test)]
mod spending_tracker_tests {
    use super::*;
    use crate::spend::Tracker;
    use subc_client_rs::CapabilityProvider;

    /// Every route to the tracker says that we understand its word about
    /// limits; without that the tracker leaves the word out.
    #[test]
    fn calls_to_the_tracker_name_the_word_they_understand() {
        let consumer = SharedConsumer::to("unused".into());
        assert_eq!(consumer.spend.consumer_capabilities(), ["limits-known/v1"]);
    }

    #[test]
    fn a_tracker_that_does_not_run_is_still_installed() {
        for (provider, tracker) in [
            (
                CapabilityProvider::Running("astrocyte".into()),
                Some(Tracker::Installed),
            ),
            (
                CapabilityProvider::Away(Vec::new()),
                Some(Tracker::Installed),
            ),
            (CapabilityProvider::NotOffered, Some(Tracker::Missing)),
            (CapabilityProvider::Unknown, None),
        ] {
            assert_eq!(tracker_of(provider.clone()), tracker, "{provider:?}");
        }
    }
}

#[cfg(test)]
mod engram_reply_tests {
    use super::engram_result;
    use serde_json::json;

    #[test]
    fn an_engram_answer_is_read_from_its_result_member() {
        let heads = json!({"account": "a", "device": "d", "devices": []});
        assert_eq!(engram_result(json!({"result": heads.clone()})), Ok(heads));
        assert_eq!(
            engram_result(json!({"account": "a"})),
            Err("malformed_reply".to_owned())
        );
    }
}

#[cfg(test)]
mod core_attempt_tests {
    use super::core_attempt;
    use crate::prefrontal::Attempt;
    use subc_client_rs::CallError;
    use subc_protocol::ErrorBody;

    /// A refusal core sends itself is core's answer, even one coded
    /// `unknown_module`.
    #[test]
    fn core_refusals_and_failures_keep_their_meaning() {
        let own = ErrorBody::new("unknown_module", "core's own refusal");
        for error in [
            CallError::Module(own.clone()),
            CallError::RouteDead(Box::new(own)),
        ] {
            match core_attempt("persona.workspace_document", Err(error)) {
                Attempt::Settled(Err(refusal)) => {
                    assert_eq!(refusal.code, "unknown_module");
                    assert_eq!(refusal.message, "core's own refusal");
                }
                other => panic!("{other:?}"),
            }
        }
        let lost = CallError::OutcomeUnknown("no answer in time".into());
        match core_attempt("persona.workspace_document", Err(lost)) {
            Attempt::Settled(Err(refusal)) => assert_eq!(refusal.code, "unavailable"),
            other => panic!("{other:?}"),
        }
        let answer = br#"{"state":"no_root","workspace_id":"ws-a"}"#.to_vec();
        match core_attempt("persona.workspace_document", Ok(answer)) {
            Attempt::Settled(Ok(value)) => assert_eq!(value["workspace_id"], "ws-a"),
            other => panic!("{other:?}"),
        }
    }
}

/// Every `summarizer.watch` streaming on a harness switch route, by channel
/// and chat: the id of its registration and the sender that ends it. The
/// chat is the key as its three fields, never a string joining them: a
/// runner, harness or session may contain the joining character, and two
/// different chats must never share an entry.
type SwitchWatches =
    Mutex<HashMap<(u16, crate::harness_switch::Chat), (u64, tokio::sync::oneshot::Sender<()>)>>;

/// One `summarizer.watch`'s entry in [`Handler`]'s watch map, removed when
/// this is dropped: the stream's handler holds it for as long as it
/// streams, so every way the stream ends removes the entry. A newer watch
/// of the same chat on the same route replaces the entry under another id;
/// the older registration then leaves the newer entry alone.
struct SwitchWatchRegistration<'a> {
    watches: &'a SwitchWatches,
    key: (u16, crate::harness_switch::Chat),
    id: u64,
}

impl Drop for SwitchWatchRegistration<'_> {
    fn drop(&mut self) {
        let mut watches = self
            .watches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if watches.get(&self.key).is_some_and(|(id, _)| *id == self.id) {
            watches.remove(&self.key);
        }
    }
}

/// Serves the provider ops for the daemon.
pub struct Handler {
    module: Module<SubcRunnerClient>,
    bus: Option<Arc<crate::bus::Bus>>,
    #[cfg(test)]
    removal_inputs: Option<RemovalTestInputs>,
    /// Every bound route, by channel: what the daemon said about it at bind.
    bound: Mutex<HashMap<u16, Bound>>,
    /// Run routes and the classic head tool routes that can authorize them.
    program_routes: Mutex<HashMap<u16, ProgramBinding>>,
    /// Recently resolved head residences, keyed by the stamped agent id.
    residence_cache: Mutex<HashMap<String, (Instant, Route)>>,
    app_bound: Mutex<HashMap<u16, AppCaller>>,
    app_refusals: AppRefusalLog,
    command_bound: Mutex<HashMap<u16, Principal>>,
    pack_preview_bound: Mutex<HashSet<u16>>,
    /// Routes bound to the catalog consumer service, by Entorhinal only.
    catalog_consumer_bound: Mutex<HashSet<u16>>,
    local_lab_routes: Mutex<std::collections::HashSet<u16>>,
    restore_here_routes: crate::restore::HereRoutes,
    context_bound: Mutex<std::collections::HashSet<u16>>,
    /// Every bound `agent-data` route, by channel, with the caller the
    /// daemon stamped on it.
    agent_data_bound: Mutex<HashMap<u16, String>>,
    /// Every bound `mc-harness-switch/v1` route, by channel. Only
    /// prefrontal's module binds one ([`harness_switch_admission`]).
    switch_bound: Mutex<HashSet<u16>>,
    import_bound: Mutex<HashMap<u16, crate::import::service::Caller>>,
    import_service: crate::import::service::Service,
    /// Every `summarizer.watch` streaming on a harness switch route, by
    /// channel and chat, with the id of its registration and the sender
    /// that ends it (`summarizer.unwatch`, a newer watch of the chat there,
    /// or the route bound again). An entry lives exactly as long as its
    /// stream: however the stream ends, its handler removes it in the same
    /// step ([`SwitchWatchRegistration`]). So the map holds one entry per
    /// live stream, and the daemon's bound on concurrent streams bounds it.
    switch_watches: SwitchWatches,
    /// Every route the daemon bound under a flow's scope, by channel, with
    /// its stamp. Such a route reaches only the flow operations
    /// ([`crate::docs_proposals::flow`]), whatever surface it targets.
    flow_bound: Mutex<HashMap<u16, FlowRoute>>,
    flow_logs: ReadLogWindows,
    answer_routes: Mutex<HashMap<u16, AnswerRoute>>,
}

#[cfg(test)]
struct RemovalTestInputs {
    computer: String,
    now: std::sync::atomic::AtomicI64,
    receipts: Mutex<HashMap<String, crate::app_read::project_removal::Receipt>>,
}

/// What the daemon stamped on a flow-scoped route at bind.
#[derive(Clone, Debug)]
struct FlowRoute {
    principal: Option<Principal>,
    scope: Option<subc_protocol::scope::ScopeStamp>,
}

struct ProgramBinding {
    handle: RouteHandle,
    kind: ProgramRoute,
}

enum ProgramRoute {
    Head {
        scope: ScopeParent,
        route: Box<Route>,
        live: bool,
    },
    Run {
        scope: Arc<ScopeStamp>,
    },
}

/// Who a route's answers go to, recorded at bind so a slow answer can be
/// logged with its session and calling module.
struct AnswerRoute {
    session: Option<String>,
    caller: Option<String>,
}

/// Log an answer that took 500 ms or more, so a runner's "late reply" can be
/// checked against ck-mc's side. From 1,500 ms, the deadline runners give a
/// step hook, it is a warning. The two import operations that write answer
/// "still running" after [`WAIT`](crate::import::service::WAIT) by design,
/// hundreds of times in a long import, so they warn only when they are more
/// than a second later than that. The time runs from the request's arrival to
/// the handler's return: a Setup or notice is answered when it is queued,
/// so this is the wait the runner saw, not the session's later work. `slots`
/// are the connection's handler slots as the answer leaves
/// ([`handler_slots`]). Keeper read timings separate acquiring a snapshot from
/// work done inside it; if the request times out, each is counted to that point.
fn log_slow_answer(
    elapsed: Duration,
    body: &[u8],
    route: Option<&AnswerRoute>,
    slots: &str,
    keeper_read: Option<(Duration, Duration)>,
) {
    let elapsed_ms = elapsed.as_millis();
    if elapsed_ms < 500 {
        return;
    }
    let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let op = request
        .get("method")
        .or_else(|| request.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let session = route
        .and_then(|route| route.session.as_deref())
        .unwrap_or("");
    let caller = route
        .and_then(|route| route.caller.as_deref())
        .unwrap_or("");
    let reader_wait_ms = keeper_read.map(|(wait, _)| wait.as_millis());
    let query_ms = keeper_read.map(|(_, query)| query.as_millis());
    let late = if matches!(
        op,
        crate::import::IMPORT_PROJECT | crate::import::IMPORT_RUN
    ) {
        elapsed > crate::import::service::WAIT + Duration::from_secs(1)
    } else {
        elapsed_ms >= 1500
    };
    if late {
        tracing::warn!(
            op,
            elapsed_ms,
            session,
            caller,
            slots,
            reader_wait_ms,
            query_ms,
            "ck-mc slow answer"
        );
    } else {
        tracing::info!(
            op,
            elapsed_ms,
            session,
            caller,
            slots,
            reader_wait_ms,
            query_ms,
            "ck-mc slow answer"
        );
    }
}

/// The connection's handler slots, for the slow-answer line: for each pool,
/// the slots in use out of its limit, the requests waiting for one, and how
/// long the oldest of them has waited. A request waits for a slot before
/// ck-mc's handler starts, so no other ck-mc line counts that wait; the
/// client library itself warns once one has waited two seconds.
fn handler_slots(pools: &[subc_client_rs::RequestPoolSnapshot]) -> String {
    pools
        .iter()
        .map(|pool| {
            format!(
                "{}:{}/{} waiting={} oldest_wait_ms={}",
                pool.pool.name(),
                pool.in_use,
                pool.limit,
                pool.waiting,
                pool.oldest_wait.map_or(0, |wait| wait.as_millis())
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Debug)]
struct AppCaller {
    principal: Principal,
    harness: String,
    operator_app: Option<String>,
    /// Whether the route is ck-mc's management surface. Only a Direct caller
    /// on the internal service reaches every app read; every other caller
    /// gets the list for its kind, whichever surface it bound.
    management: bool,
}

impl AppCaller {
    fn kind(&self) -> &'static str {
        if matches!(self.principal, Principal::Direct) {
            "direct"
        } else if self.relayed_as("fed-phone:") {
            "phone"
        } else {
            "remote_desktop"
        }
    }

    fn log_bind(&self) {
        let surface = if self.management {
            "management"
        } else {
            "mc-app-read/v1"
        };
        tracing::info!(
            caller_kind = self.kind(),
            stamped = self.operator_app.is_some(),
            app = self.operator_app.as_deref().unwrap_or("none"),
            surface,
            // The caller's own name for itself, so an unstamped local caller
            // can be told from the desktop app in the log.
            harness = %self.harness,
            "ck-mc: app read route admitted"
        );
    }

    fn check_admission(&self, otherwise: impl FnOnce() -> Refusal) -> Result<(), Refusal> {
        if matches!(self.principal, Principal::Direct) {
            if self.operator_app.as_deref() != Some("alfonso-desktop") {
                return Err(Refusal::new(
                    "operator_carrier_required",
                    "Magic Context serves a local app only when the CortexKit service confirms that it is the Alfonso app. On macOS, trust a development build with `ck app trust`.",
                    None,
                ));
            }
        } else if !(self.relayed_as("fed-phone:") || self.relayed_as("fed-app:")) {
            return Err(otherwise());
        }
        Ok(())
    }

    fn relayed_as(&self, prefix: &str) -> bool {
        matches!(&self.principal, Principal::Reserved { module_id } if module_id == "callosum")
            && self.harness.starts_with(prefix)
    }

    fn allows_method(&self, method: &str) -> bool {
        // Called after admission. Naming the internal service does not widen
        // the reads available to a Callosum caller.
        if matches!(self.principal, Principal::Direct) && !self.management {
            true
        } else if self.relayed_as("fed-app:") {
            management_app_methods().any(|candidate| candidate == method)
        } else {
            PHONE_APP_METHODS.contains(&method)
        }
    }

    fn quota(&self) -> String {
        if matches!(self.principal, Principal::Direct) {
            "direct".into()
        } else {
            self.harness.clone()
        }
    }
}

/// The reads a phone relayed through Callosum may make. Through
/// `context.states` it gets the per-part token counts and stamp states of
/// the messages it names, never their text. [`AppCaller::allows_method`]
/// gives this list to every caller except the remote desktop and a Direct
/// route on the internal service.
const PHONE_APP_METHODS: &[&str] = &[
    "session_data.read",
    "context.cache_why",
    "context.search",
    "context.watch",
    "context.states",
];

/// The reads only the remote desktop (a `fed-app:` harness) gets on top of
/// the phone's: the rendered head of a session's context, its summaries,
/// and the project-wide stores (memories, observations, facts, the dreamer,
/// sessions and notes).
const DESKTOP_ONLY_RELAYED_APP_METHODS: &[&str] = &[
    "context.head",
    "context.head_section",
    "context.compartment",
    crate::app_read::FIT_METHOD,
    "memories.stats",
    "memories.page",
    "memories.get",
    "observations.page",
    "facts.page",
    "dreamer.status",
    "dreamer.runs",
    "dreamer.run",
    "sessions.page",
    "notes.page",
    "projects.list",
    crate::app_read::project_removal::REVIEW,
    crate::app_read::project_removal::STATUS,
];

fn management_app_methods() -> impl Iterator<Item = &'static str> {
    PHONE_APP_METHODS
        .iter()
        .chain(DESKTOP_ONLY_RELAYED_APP_METHODS)
        .copied()
}

fn provider_declarations() -> ProviderDeclarations {
    // Connected Devices grants paired phones and desktop apps access to
    // management operations. Use dispatch's allowlists so the declaration
    // advertises only the operations dispatch serves to each audience.
    let mut names: Vec<_> = management_app_methods().collect();
    names.sort_unstable();
    let operations = names
        .into_iter()
        .map(|name| {
            let audience: &[&str] = if PHONE_APP_METHODS.contains(&name) {
                &["app", "phone"]
            } else {
                &["app"]
            };
            let (title, description) = crate::app_read::operation_copy::of(name);
            json!({
                "surface": "management", "name": name, "audience": audience,
                "title": title, "description": description,
            })
        })
        .collect();
    ProviderDeclarations::from([
        (
            "callosum".into(),
            serde_json::Map::from_iter([
                ("version".into(), json!(1)),
                ("phone_operations".into(), Value::Array(operations)),
            ]),
        ),
        // Search reads the embedding and rerank keys named in settings from
        // Claustrum's embedding-provider credential group.
        (
            "claustrum".into(),
            serde_json::Map::from_iter([
                ("v".into(), json!(1)),
                (
                    "grants".into(),
                    json!([
                        {"category": "embedding-provider", "operation": "list"},
                        {"category": "embedding-provider", "operation": "read"}
                    ]),
                ),
            ]),
        ),
    ])
}

fn app_methods() -> impl Iterator<Item = &'static str> {
    management_app_methods().chain(std::iter::once(crate::app_read::docs::METHOD))
}

/// The name to log for a requested method: its own name when it is known,
/// else `unknown`. An unknown name can contain private text, so the log
/// names it only as `unknown`, and all unknown names share one window for
/// limiting repeated log lines.
fn flow_log_operation(name: &str) -> &'static str {
    app_methods()
        .chain(cortexkit_role_user_commands::MODULE_OPS.iter().copied())
        .chain(
            crate::docs_proposals::flow::FLOW_ROUTE_METHODS
                .iter()
                .copied(),
        )
        .chain(crate::context_read::OPS)
        .chain(cortexkit_role_agent_data::REQUIRED_OPS.iter().copied())
        .chain(step::REQUIRED_OPS.iter().copied())
        .chain([
            crate::attribution::read::METHOD,
            ops::COMPACTION_SETUP,
            ops::COMPACTION_NOTICE,
            ops::COMPACTION_RIDE,
            "role.describe",
            "tool.catalog",
        ])
        .find(|candidate| *candidate == name)
        .or_else(|| {
            crate::catalog::definition()
                .tool(name)
                .map(|tool| tool.name.as_str())
        })
        .unwrap_or("unknown")
}

type ReadLogKey = (&'static str, String, Option<String>);

struct ReadLogWindow {
    next_log: tokio::time::Instant,
    suppressed: u64,
}

#[derive(Default)]
struct ReadLogWindows(Mutex<HashMap<ReadLogKey, ReadLogWindow>>);

impl ReadLogWindows {
    fn take_suppressed(&self, op: &'static str, code: &str, key: Option<&str>) -> Option<u64> {
        let mut windows = self.0.lock().expect("read log windows");
        let now = tokio::time::Instant::now();
        let window = windows
            .entry((op, code.to_owned(), key.map(str::to_owned)))
            .or_insert(ReadLogWindow {
                next_log: now,
                suppressed: 0,
            });
        if now < window.next_log {
            window.suppressed = window.suppressed.saturating_add(1);
            return None;
        }
        window.next_log = now + Duration::from_secs(60);
        Some(std::mem::take(&mut window.suppressed))
    }
}

#[derive(Default)]
struct AppRefusalLog(ReadLogWindows);

impl AppRefusalLog {
    fn record(&self, caller: &AppCaller, method: Option<&str>, refusal: &Refusal) {
        if refusal.code == "store_unavailable" {
            // SQLite failures already have a warning at the store boundary.
            return;
        }
        // Unknown method names are caller input. Log them under one fixed
        // label so they cannot leak values or create a new bucket per request.
        let op = app_methods()
            .find(|candidate| Some(*candidate) == method)
            .unwrap_or("unknown");
        let field = refusal
            .detail
            .as_ref()
            .and_then(|detail| detail.get("field"))
            .and_then(Value::as_str);
        let Some(suppressed) = self.0.take_suppressed(op, &refusal.code, field) else {
            return;
        };
        tracing::info!(
            op,
            code = refusal.code.as_str(),
            field,
            caller_kind = caller.kind(),
            app = caller.operator_app.as_deref(),
            suppressed,
            "ck-mc: app read refused"
        );
    }
}

enum AppAnswer {
    Read(Vec<u8>),
    Watch(crate::app_read::Subscription),
}

/// Whether a route is opened to the `mc-harness-switch/v1` service, on any
/// module: a route to another module's service of that name is refused at
/// admission rather than judged as an app route.
/// A harness switch refusal as the route answers it: an error frame with
/// its code, message and detail.
fn refusal_outcome(refusal: Refusal) -> HandlerOutcome {
    match refusal.detail {
        Some(detail) => HandlerOutcome::ErrorWithDetail {
            code: refusal.code,
            message: refusal.message,
            detail,
        },
        None => HandlerOutcome::Error {
            code: refusal.code,
            message: refusal.message,
        },
    }
}

fn harness_switch_route(request: &RouteBindRequest) -> bool {
    matches!(&request.target, RouteTarget::InternalService { service_id, .. } if service_id == crate::harness_switch::SERVICE_ID)
}

fn import_route(request: &RouteBindRequest) -> bool {
    matches!(&request.target, RouteTarget::InternalService { service_id, .. } if service_id == crate::import::SERVICE_ID)
}

fn import_admission(request: &RouteBindRequest) -> Result<crate::import::service::Caller, Refusal> {
    use crate::import::service::Caller;
    if matches!(&request.target, RouteTarget::InternalService { module_id, .. } if module_id == crate::MODULE_ID)
        && !crate::docs_proposals::flow::flow_scoped(request.scope.as_ref())
    {
        match &request.principal {
            Some(Principal::Reserved { module_id }) if module_id == "prefrontal" => {
                return Ok(Caller::Prefrontal);
            }
            Some(Principal::Direct)
                if request.scope.is_none()
                    && request
                        .peer
                        .operator_app
                        .as_ref()
                        .map(|stamp| stamp.app.as_str())
                        == Some("alfonso-desktop") =>
            {
                return Ok(Caller::Desktop);
            }
            _ => {}
        }
    }
    Err(Refusal::new(
        "caller_forbidden",
        "Only Prefrontal outside flows or the local Alfonso Desktop without a scope may open an import route to ck-mc.",
        None,
    ))
}

fn catalog_consumer_route(request: &RouteBindRequest) -> bool {
    matches!(&request.target, RouteTarget::InternalService { service_id, .. } if service_id == crate::memory_profile::consumer::SERVICE_ID)
}

/// A catalog consumer route is bound only on ck-mc's own service, and only
/// for Entorhinal's module, by the principal the daemon stamped on the bind.
fn catalog_consumer_admission(request: &RouteBindRequest) -> Result<(), Refusal> {
    let target = matches!(&request.target,
        RouteTarget::InternalService { module_id, service_id }
        if module_id == crate::MODULE_ID && service_id == crate::memory_profile::consumer::SERVICE_ID);
    let caller = matches!(&request.principal,
        Some(Principal::Reserved { module_id }) if module_id == "entorhinal");
    if !target || !caller {
        return Err(Refusal::new(
            "not_permitted",
            "Only reserved:entorhinal may open a catalog consumer route to ck-mc.",
            None,
        ));
    }
    Ok(())
}

/// A harness switch route is bound only on ck-mc's own service, and only for
/// prefrontal's module, by the principal the daemon stamped on the bind;
/// nothing in a request decides who the caller is.
fn harness_switch_admission(request: &RouteBindRequest) -> Result<(), Refusal> {
    let target = matches!(&request.target,
        RouteTarget::InternalService { module_id, service_id }
        if module_id == crate::MODULE_ID && service_id == crate::harness_switch::SERVICE_ID);
    if !target || !crate::harness_switch::admitted(request.principal.as_ref()) {
        return Err(crate::harness_switch::caller_forbidden());
    }
    Ok(())
}

/// Whether a route is opened to the `agent-data` service: by its target or
/// by the role it declares.
fn agent_data_route(request: &RouteBindRequest) -> bool {
    matches!(&request.target, RouteTarget::InternalService { service_id, .. } if service_id == cortexkit_role_agent_data::SERVICE_ID)
        || request
            .role_versions
            .as_ref()
            .is_some_and(|roles| roles.contains_key(cortexkit_role_agent_data::ROLE))
}

/// An `agent-data` route is bound only on ck-mc's own service, and only for
/// the caller the contract admits. The caller is the principal the daemon
/// stamped on the bind, never anything the caller says, and it is checked
/// again on every request before the request is decoded.
fn agent_data_admission(
    request: &RouteBindRequest,
) -> Result<String, cortexkit_role_agent_data::errors::ErrorBody> {
    use cortexkit_role_agent_data::errors::{ErrorBody, RefusalCode};
    let target = matches!(&request.target,
        RouteTarget::InternalService { module_id, service_id }
        if module_id == crate::MODULE_ID && service_id == cortexkit_role_agent_data::SERVICE_ID);
    let caller = principal_text(request.principal.as_ref());
    if !target || !cortexkit_role_agent_data::caller_admitted(&caller) {
        return Err(ErrorBody::new(
            RefusalCode::CallerForbidden,
            format!(
                "Only {} may open an agent-data route to ck-mc.",
                cortexkit_role_agent_data::ADMITTED_CALLER
            ),
        ));
    }
    Ok(caller)
}

/// An agent-data reply as it goes on the wire: the body inside
/// `{"result": …}`, the envelope every module reply uses and Entorhinal's
/// participant client decodes. The reply is already one JSON object, so it
/// is wrapped without parsing it again. A refusal is an ERROR frame instead.
fn agent_data_result(reply: Vec<u8>) -> Vec<u8> {
    let mut wire = Vec::with_capacity(reply.len() + 11);
    wire.extend_from_slice(b"{\"result\":");
    wire.extend_from_slice(&reply);
    wire.push(b'}');
    wire
}

/// A principal as the agent-data contract spells callers:
/// `reserved:<module id>`, `direct` or `unverified`; empty when the daemon
/// stamped none.
fn principal_text(principal: Option<&Principal>) -> String {
    match principal {
        Some(Principal::Reserved { module_id }) => format!("reserved:{module_id}"),
        Some(Principal::Direct) => "direct".to_owned(),
        Some(Principal::Unverified) => "unverified".to_owned(),
        None => String::new(),
    }
}

fn context_admission(request: &RouteBindRequest) -> Result<(), Refusal> {
    let target = matches!(&request.target,
        RouteTarget::InternalService { module_id, service_id }
        if module_id == crate::MODULE_ID && service_id == crate::context_read::ROLE.0);
    let principal = matches!(&request.principal,
        Some(Principal::Reserved { module_id }) if module_id == "colliculus");
    let version = request.role_versions.as_ref().is_none_or(|roles| {
        roles.len() == 1
            && roles.get(crate::context_read::ROLE.0).map(String::as_str)
                == Some(crate::context_read::ROLE.1)
    });
    if !target || !principal || !version || request.scope.is_some() {
        return Err(Refusal::new(
            "not_permitted",
            "Context reads require an attested colliculus service route.",
            None,
        ));
    }
    Ok(())
}

fn app_admission(request: &RouteBindRequest) -> Result<AppCaller, Refusal> {
    let refused = || {
        Refusal::new(
            "not_permitted",
            "App reads require an unscoped operator app route.",
            None,
        )
    };
    let management = match &request.target {
        RouteTarget::InternalService {
            module_id,
            service_id,
        } if module_id == crate::MODULE_ID && service_id == crate::app_read::ROLE.0 => false,
        RouteTarget::ManagementSurface { module_id } if module_id == crate::MODULE_ID => true,
        _ => return Err(refused()),
    };
    if request.scope.is_some()
        || request.role_versions.as_ref().is_some_and(|roles| {
            roles.iter().any(|(name, version)| {
                name != crate::app_read::ROLE.0 || version != crate::app_read::ROLE.1
            })
        })
    {
        return Err(refused());
    }
    let caller = AppCaller {
        principal: request.principal.clone().ok_or_else(refused)?,
        harness: request.identity.harness.clone(),
        operator_app: request
            .peer
            .operator_app
            .as_ref()
            .map(|stamp| stamp.app.clone()),
        management,
    };
    caller.check_admission(refused)?;
    Ok(caller)
}

/// The roles of the two published contracts a runner also reaches ck-mc
/// through, each on a route of its own.
const TOOL_ROLE: (&str, &str) = ("tool-provider", "v1");
const HOOK_ROLE: (&str, &str) = (step::ROLE, step::VERSION);

/// A bound route: the session it concerns and the role it was opened for.
#[derive(Clone)]
struct Bound {
    route: Route,
    role: RouteRole,
    lab_scope: bool,
}

/// The roles ck-mc serves, one per route.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteRole {
    Compaction,
    Tools,
    Hooks,
    /// A classic route that declared no role. `tool-provider/v1` lets a consumer
    /// reach `role.describe` and `tool.catalog` by name on any route (core
    /// fetches a plan's catalog that way), so such a route gets those two
    /// ops and nothing else.
    Discovery,
}

impl RouteRole {
    /// The role a route declares, when it declares exactly one ck-mc serves,
    /// or [`RouteRole::Discovery`] when it declares none.
    fn declared(roles: Option<&std::collections::BTreeMap<String, String>>) -> Option<Self> {
        let Some(roles) = roles.filter(|roles| !roles.is_empty()) else {
            return Some(Self::Discovery);
        };
        if roles.len() != 1 {
            return None;
        }
        let (name, version) = roles.iter().next()?;
        match (name.as_str(), version.as_str()) {
            COMPACTION_ROLE => Some(Self::Compaction),
            TOOL_ROLE => Some(Self::Tools),
            HOOK_ROLE => Some(Self::Hooks),
            _ => None,
        }
    }
}

impl Handler {
    async fn pack_preview_dispatch(
        &self,
        channel: u16,
        body: &[u8],
    ) -> Option<Result<Value, Refusal>> {
        use crate::memory_profile::PACK_CHANGE_PREVIEW;
        // Only the dedicated route inspects the body here. Session traffic
        // can carry large frames and already has its own decoder.
        if !self
            .pack_preview_bound
            .lock()
            .expect("pack preview routes")
            .contains(&channel)
        {
            return None;
        }
        let mut request = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
        let params = match crate::app_read::object(&request, &["method", "params"])
            .and_then(|envelope| crate::app_read::string(envelope, "method"))
        {
            Ok(PACK_CHANGE_PREVIEW) => request["params"].take(),
            Ok(other) => return Some(Err(Refusal::unknown_method(other))),
            Err(error) => return Some(Err(error)),
        };
        Some(self.module.app_read().pack_change_preview(params).await)
    }

    /// The answer of every route that needs no more of the request than its
    /// channel and body: import, the pack preview, the catalog consumer,
    /// flows, the attribution read and commands. `check` supplies the delete
    /// approval for commands that remove data.
    /// `None` leaves the request to the session and tool routes, which need
    /// the request's context.
    async fn routed(
        &self,
        channel: u16,
        body: &[u8],
        check: crate::user_commands::delete_approval::Check<'_>,
    ) -> Option<HandlerOutcome> {
        if let Some(answer) = self
            .restore_here_routes
            .answer(channel, body, || self.module.store_paths())
            .await
        {
            return Some(answer.map_or_else(refusal_outcome, HandlerOutcome::Response));
        }
        if let Some(answer) = self.import_request(channel, body).await {
            return Some(answer);
        }
        if let Some(answer) = self.chat_erase(channel, body).await {
            return Some(answer);
        }
        let answer = match self.pack_preview_dispatch(channel, body).await {
            Some(answer) => Some(answer),
            None => self.catalog_consumer_dispatch(channel, body).await,
        };
        if let Some(answer) = answer {
            return Some(match answer {
                Ok(result) => HandlerOutcome::Response(crate::app_read::result_bytes(result)),
                Err(error) => match error.detail {
                    Some(detail) => HandlerOutcome::ErrorWithDetail {
                        code: error.code,
                        message: error.message,
                        detail,
                    },
                    None => HandlerOutcome::Error {
                        code: error.code,
                        message: error.message,
                    },
                },
            });
        }
        if let Some(answer) = self.flow_request(channel, body).await {
            return Some(answer);
        }
        if let Some(answer) = self.attribution_read(channel, body) {
            return Some(answer);
        }
        self.command_with_check(channel, body, check)
            .await
            .map(|answer| match answer {
                Ok(value) => {
                    HandlerOutcome::Response(serde_json::to_vec(&value).expect("command reply"))
                }
                Err(error) => HandlerOutcome::ErrorWithDetail {
                    code: error.code,
                    message: error.message,
                    detail: error.detail.unwrap_or(Value::Null),
                },
            })
    }

    /// `catalog_consumer.check` or `catalog_consumer.prefetch` on a bound
    /// catalog consumer route: the answer or the refusal. `None` for any
    /// other channel.
    async fn catalog_consumer_dispatch(
        &self,
        channel: u16,
        body: &[u8],
    ) -> Option<Result<Value, Refusal>> {
        if !self
            .catalog_consumer_bound
            .lock()
            .expect("catalog consumer routes")
            .contains(&channel)
        {
            return None;
        }
        // Read strictly, like every document the memory pack checks read: a
        // repeated key is refused, never resolved to its last value.
        let mut request = match crate::strict_json::from_slice(body) {
            Ok(request) => request,
            Err(_) => {
                return Some(Err(Refusal::new(
                    "invalid_params",
                    "The request is not strict JSON: it does not parse, or it repeats a key.",
                    None,
                )))
            }
        };
        let method = match request.get("method").and_then(Value::as_str) {
            Some(method) if crate::memory_profile::consumer::OPS.contains(&method) => {
                method.to_owned()
            }
            Some(other) => return Some(Err(Refusal::unknown_method(other))),
            None => return Some(Err(crate::app_read::invalid("method"))),
        };
        let params = request["params"].take();
        Some(self.module.catalog_consumer(&method, params).await)
    }

    pub fn new(module: Module<SubcRunnerClient>) -> Self {
        let import_service = crate::import::service::Service::new(Arc::new(
            crate::import::backend::Production::new(module.clone()),
        ));
        Self {
            module,
            bus: None,
            #[cfg(test)]
            removal_inputs: None,
            bound: Mutex::default(),
            program_routes: Mutex::default(),
            residence_cache: Mutex::default(),
            app_bound: Mutex::default(),
            app_refusals: AppRefusalLog::default(),
            command_bound: Mutex::default(),
            pack_preview_bound: Mutex::default(),
            catalog_consumer_bound: Mutex::default(),
            local_lab_routes: Mutex::default(),
            restore_here_routes: Default::default(),
            context_bound: Mutex::default(),
            agent_data_bound: Mutex::default(),
            switch_bound: Mutex::default(),
            import_bound: Mutex::default(),
            import_service,
            switch_watches: Mutex::default(),
            flow_bound: Mutex::default(),
            flow_logs: ReadLogWindows::default(),
            answer_routes: Mutex::default(),
        }
    }

    pub fn with_bus(mut self, bus: Arc<crate::bus::Bus>) -> Self {
        self.bus = Some(bus);
        self
    }

    async fn import_request(&self, channel: u16, body: &[u8]) -> Option<HandlerOutcome> {
        let caller = self
            .import_bound
            .lock()
            .expect("import routes")
            .get(&channel)
            .copied()?;
        Some(match self.import_service.handle(caller, body).await {
            Ok(bytes) => HandlerOutcome::Response(bytes),
            Err(error) => refusal_outcome(error),
        })
    }

    /// A request on a flow-scoped route: the flow operation's answer, or the
    /// refusal of anything else. `None` for a route bound under no flow.
    async fn flow_request(&self, channel: u16, body: &[u8]) -> Option<HandlerOutcome> {
        use crate::docs_proposals::flow;
        let route = self
            .flow_bound
            .lock()
            .expect("flow routes")
            .get(&channel)
            .cloned()?;
        let error = |error: subc_protocol::ErrorBody| match error.detail {
            Some(detail) => HandlerOutcome::ErrorWithDetail {
                code: error.code,
                message: error.message,
                detail,
            },
            None => HandlerOutcome::Error {
                code: error.code,
                message: error.message,
            },
        };
        let refuse = |op, refusal: subc_protocol::ErrorBody, safe_message: Option<String>, kind| {
            if let Some(suppressed) = self.flow_logs.take_suppressed(op, &refusal.code, kind) {
                let reason = safe_message.as_deref().unwrap_or(&refusal.message);
                tracing::info!(
                    op,
                    code = refusal.code.as_str(),
                    reason = %reason,
                    suppressed,
                    "ck-mc: flow read refused"
                );
            }
            Some(error(refusal))
        };
        let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let op = match flow::flow_route_method(&request) {
            Ok(op) => op,
            Err(name) => {
                let op = flow_log_operation(name);
                let safe_message = (op != name).then(|| flow::flow_route_refusal_message(op));
                return refuse(op, flow::flow_route_refusal(name), safe_message, None);
            }
        };
        // The caller is judged from the daemon's bind stamp, before any
        // argument is read.
        let flow_id =
            match flow::authorize_caller(op, route.principal.as_ref(), route.scope.as_ref()) {
                Ok(flow_id) => flow_id,
                Err(message) => {
                    return refuse(
                        op,
                        subc_protocol::ErrorBody::new("caller_forbidden", message),
                        None,
                        None,
                    );
                }
            };
        if op == crate::diagnostics_findings::OP {
            return Some(
                crate::diagnostics_findings::handle(self.module.store_db(), &request).await,
            );
        }
        let agent_id = route
            .scope
            .as_ref()
            .and_then(|scope| scope.attributes.agent_id.as_deref());
        let result = flow::handle(
            self.module.store_db(),
            &request,
            agent_id,
            crate::docs_proposals::heads::lookup(self.module.runner_client()),
        )
        .await;
        if let Err(flow::ReadRefusal::NotAddressed(reason)) = result {
            return refuse(
                op,
                flow::ReadRefusal::NotAddressed(reason).into(),
                Some(reason.into()),
                Some(reason),
            );
        }
        if let Some(suppressed) = self
            .flow_logs
            .take_suppressed(op, "admitted", Some(flow_id))
        {
            tracing::info!(op, flow_id, suppressed, "ck-mc: flow read admitted");
        }
        Some(match result {
            Ok(reply) => HandlerOutcome::Response(
                serde_json::to_vec(&reply).expect("flow replies serialize"),
            ),
            Err(refusal) => error(refusal.into()),
        })
    }

    /// An `mc-harness-switch/v1` request on `channel`, when that channel is
    /// a bound harness switch route: the answer or the refusal. `None` for
    /// any other channel.
    async fn harness_switch(&self, channel: u16, body: &[u8]) -> Option<Result<Value, Refusal>> {
        if !self.switch_bound_on(channel) {
            return None;
        }
        Some(crate::harness_switch::handle(&self.module, body).await)
    }

    fn switch_bound_on(&self, channel: u16) -> bool {
        self.switch_bound
            .lock()
            .expect("harness switch routes")
            .contains(&channel)
    }

    /// `summarizer.watch` and `summarizer.unwatch` on a bound harness switch
    /// route. A watch streams one hint naming the chat for every change of
    /// its `summarizer` object, using the apps' own watch for that chat,
    /// until `summarizer.unwatch` of the chat on this route, or the route
    /// closes. `None` for any other request.
    async fn harness_switch_watch(&self, ctx: &RequestCtx, body: &[u8]) -> Option<HandlerOutcome> {
        let channel = ctx.route_handle().channel;
        if !self.switch_bound_on(channel) {
            return None;
        }
        let (watch, chat) = crate::harness_switch::watch_params(body)?;
        let chat = match chat {
            Ok(chat) => chat,
            Err(refusal) => return Some(refusal_outcome(refusal)),
        };
        if !watch {
            return Some(HandlerOutcome::Response(
                crate::harness_switch::unwatch_bytes(self.switch_unwatch(channel, &chat)),
            ));
        }
        let subscription =
            match crate::harness_switch::summarizer_subscribe(&self.module, &chat).await {
                Ok(subscription) => subscription,
                Err(refusal) => return Some(refusal_outcome(refusal)),
            };
        self.stream_switch_watch(
            channel,
            &chat,
            subscription,
            ctx.cancelled(),
            |bytes| async move { ctx.emit(bytes).await.is_ok() },
        )
        .await;
        Some(HandlerOutcome::Streamed)
    }

    /// Stream one `summarizer.watch` of `chat` on `channel` until it ends:
    /// `cancelled` resolves, `summarizer.unwatch` or a newer watch of the
    /// chat on this route or the route bound again stops it, or the watch
    /// itself ends (its subscription ended, or `emit` failed because the
    /// caller's connection is gone). Its entry in the watch map is removed
    /// on each of these, and when this future is dropped unfinished.
    async fn stream_switch_watch<F, Fut>(
        &self,
        channel: u16,
        chat: &crate::harness_switch::Chat,
        subscription: crate::app_read::Subscription,
        cancelled: impl std::future::Future,
        emit: F,
    ) where
        F: FnMut(Vec<u8>) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let (stopped, _registration) = self.switch_watch_register(channel, chat);
        let watching = crate::harness_switch::watch_loop(&self.module, chat, subscription, emit);
        tokio::select! {
            _ = cancelled => {}
            _ = stopped => {}
            () = watching => {}
        }
    }

    /// Record a `summarizer.watch` of `chat` on `channel`. The receiver
    /// resolves when the watch must end: `summarizer.unwatch` of the chat on
    /// this route, a newer watch of it there, or the channel bound again.
    /// Dropping the returned registration removes the entry, unless a newer
    /// watch has replaced it.
    fn switch_watch_register(
        &self,
        channel: u16,
        chat: &crate::harness_switch::Chat,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        SwitchWatchRegistration<'_>,
    ) {
        static IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let key = (channel, chat.clone());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        self.switch_watches
            .lock()
            .expect("harness switch watches")
            .insert(key.clone(), (id, stop));
        (
            stopped,
            SwitchWatchRegistration {
                watches: &self.switch_watches,
                key,
                id,
            },
        )
    }

    /// End the watch of `chat` on `channel`; whether there was one.
    fn switch_unwatch(&self, channel: u16, chat: &crate::harness_switch::Chat) -> bool {
        self.switch_watches
            .lock()
            .expect("harness switch watches")
            .remove(&(channel, chat.clone()))
            .is_some()
    }

    /// An `agent-data` request on `channel`, when that channel is a bound
    /// `agent-data` route: the reply's bytes or the contract's refusal.
    /// `None` for any other channel.
    async fn agent_data(
        &self,
        channel: u16,
        body: &[u8],
    ) -> Option<Result<Vec<u8>, cortexkit_role_agent_data::errors::ErrorBody>> {
        let caller = self
            .agent_data_bound
            .lock()
            .expect("agent-data routes")
            .get(&channel)
            .cloned()?;
        Some(self.module.agent_data(&caller, body).await)
    }

    async fn app(
        &self,
        ctx: &RequestCtx,
        body: &[u8],
        caller: AppCaller,
    ) -> Result<HandlerOutcome, Refusal> {
        let mut subscription = match self.app_dispatch_on(body, &caller, Some(ctx)).await? {
            Some(AppAnswer::Read(bytes)) => return Ok(HandlerOutcome::Response(bytes)),
            Some(AppAnswer::Watch(subscription)) => subscription,
            None => return Ok(HandlerOutcome::Streamed),
        };
        loop {
            let notice = tokio::select! {
                _ = ctx.cancelled() => return Ok(HandlerOutcome::Streamed),
                value = subscription.recv() => match value? { Some(value) => value, None => return Ok(HandlerOutcome::Streamed) },
            };
            let bytes = crate::app_read::reply_bytes("context.watch", notice)?;
            tokio::select! {
                _ = ctx.cancelled() => return Ok(HandlerOutcome::Streamed),
                result = ctx.emit(bytes) => if result.is_err() { return Ok(HandlerOutcome::Streamed); },
            }
        }
    }

    #[cfg(test)]
    async fn app_dispatch(&self, body: &[u8], caller: &AppCaller) -> Result<AppAnswer, Refusal> {
        self.app_dispatch_on(body, caller, None)
            .await
            .map(|answer| answer.expect("a request without cancellation has an answer"))
    }

    async fn app_dispatch_on(
        &self,
        body: &[u8],
        caller: &AppCaller,
        ctx: Option<&RequestCtx>,
    ) -> Result<Option<AppAnswer>, Refusal> {
        let mut request = Value::Null;
        let answer = async {
            caller.check_admission(|| {
                Refusal::new("not_permitted", "App admission is no longer granted.", None)
            })?;
            if body.len() > 64 * 1024 {
                return Err(Refusal::new(
                    "invalid_params",
                    "App request exceeds 64 KiB.",
                    None,
                ));
            }
            request =
                serde_json::from_slice(body).map_err(|_| crate::app_read::invalid("request"))?;
            let envelope = crate::app_read::object(&request, &["method", "params"])?;
            let method = crate::app_read::string(envelope, "method")?;
            if !caller.allows_method(method) {
                let message = if caller.management {
                    format!("{method} isn't served on ck-mc's management surface.")
                } else {
                    format!("{method} isn't served for this app caller.")
                };
                let refusal = Refusal::new("unknown_method", message, None);
                // A function that exists but isn't admitted for this caller
                // won't become available just by updating the module.
                let known = management_app_methods().any(|candidate| candidate == method)
                    || method == crate::app_read::docs::METHOD;
                return Err(if known {
                    refusal
                } else {
                    crate::causes::attach(refusal, crate::causes::function_unknown())
                });
            }
            let params = envelope.get("params").cloned().unwrap_or(Value::Null);
            if method == "context.watch" {
                let subscription = self.module.app_watch(caller.quota(), params).await?;
                return Ok(Some(AppAnswer::Watch(subscription)));
            }
            if matches!(
                method,
                crate::app_read::project_removal::REVIEW | crate::app_read::project_removal::STATUS
            ) {
                let value = self.project_removal_read(method, &params).await?;
                return Ok(Some(AppAnswer::Read(crate::app_read::reply_bytes(
                    method, value,
                )?)));
            }
            let pending = self.module.app_request(method, params);
            let value = if let Some(ctx) = ctx.filter(|_| method == crate::app_read::FIT_METHOD) {
                // Drop the fit reply channel when the app drops the request.
                tokio::select! {
                    biased;
                    _ = ctx.cancelled() => return Ok(None),
                    response = pending => response?,
                }
            } else {
                pending.await?
            };
            let bytes = crate::app_read::reply_bytes(method, value)?;
            Ok(Some(AppAnswer::Read(bytes)))
        }
        .await;
        answer.inspect_err(|refusal| {
            self.app_refusals
                .record(caller, request["method"].as_str(), refusal);
        })
    }

    /// An op on a route ck-mc bound, received at `Instant::now()`.
    #[cfg(test)]
    pub(crate) async fn dispatch(&self, channel: u16, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        self.dispatch_at(channel, body, Instant::now(), None).await
    }

    #[cfg(test)]
    async fn dispatch_at(
        &self,
        channel: u16,
        body: &[u8],
        arrived: Instant,
        handle: Option<&subc_client_rs::ModuleHandle>,
    ) -> Result<Vec<u8>, Refusal> {
        self.dispatch_at_with_timing(channel, body, arrived, handle, None, &mut None)
            .await
    }

    /// An op on a route ck-mc bound, received at `arrived`: a tool call's
    /// steps are timed from then ([`crate::tool_timing`]).
    async fn dispatch_at_with_timing(
        &self,
        channel: u16,
        body: &[u8],
        arrived: Instant,
        handle: Option<&subc_client_rs::ModuleHandle>,
        request_route: Option<RouteHandle>,
        keeper_read: &mut Option<Arc<KeeperReadTiming>>,
    ) -> Result<Vec<u8>, Refusal> {
        if let Some(answer) = self
            .dispatch_program(channel, body, arrived, handle, request_route)
            .await
        {
            return answer.map_err(bound_tool_refusal);
        }
        // Every route was checked at bind (`on_bind`): one known role, and a
        // bound session unless it is a module-level hook or tool route, which
        // answers discovery only.
        let bound = self
            .bound
            .lock()
            .expect("bound routes")
            .get(&channel)
            .cloned();
        let Some(bound) = bound else {
            if let Ok(call) = tool_call(body) {
                if call.name == cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION {
                    return self.stop_session(None, &call).await;
                }
            }
            return Err(Refusal::new(
                codes::ROUTE_UNBOUND,
                "no route was bound",
                None,
            ));
        };
        let answer = match bound.role {
            RouteRole::Compaction => self.compaction(&bound.route, body, handle).await?,
            // Catalog answers are served as the exact canonical bytes the
            // catalog produced, never re-serialized.
            RouteRole::Tools | RouteRole::Discovery => {
                let discovery = matches!(bound.role, RouteRole::Discovery);
                let stop_route = (!discovery).then_some(&bound.route);
                if bound.lab_scope {
                    let keeper_miss = match keeper_tools::current(&bound.route) {
                        Ok(keeper) => {
                            let call = tool_call(body).map_err(bound_tool_refusal)?;
                            if call.name == cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION {
                                return self
                                    .stop_session(stop_route, &call)
                                    .await
                                    .map_err(bound_tool_refusal);
                            }
                            return keeper_tool(body, keeper, &bound.route, discovery, keeper_read)
                                .await
                                .map_err(bound_tool_refusal);
                        }
                        Err(miss) => miss,
                    };
                    let lab_miss = match self.module.lab_child(&bound.route) {
                        Ok(lab) => {
                            let call = tool_call(body).map_err(bound_tool_refusal)?;
                            if call.name == cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION {
                                return self
                                    .stop_session(stop_route, &call)
                                    .await
                                    .map_err(bound_tool_refusal);
                            }
                            return lab_tool(body, lab, discovery)
                                .await
                                .map_err(bound_tool_refusal);
                        }
                        Err(miss) => miss,
                    };
                    if let Some(reason) = keeper_miss.warning_reason().or(lab_miss.warning_reason())
                    {
                        tracing::warn!(
                            session = %bound.route.session.session,
                            workdir = ?bound.route.workdir,
                            runner = %bound.route.session.runner,
                            harness = %bound.route.session.harness,
                            reason,
                            "dreamer tool route did not match a keeper attempt or lab child"
                        );
                    }
                }
                if discovery {
                    return self
                        .discovery(&bound.route, body, handle)
                        .await
                        .map_err(bound_tool_refusal);
                }
                return self
                    .tool_at(&bound.route, body, arrived, handle)
                    .await
                    .map_err(bound_tool_refusal);
            }
            RouteRole::Hooks => self.hook(&bound.route, body).await?,
        };
        Ok(serde_json::to_vec(&answer).expect("answers serialize"))
    }

    /// A compaction op, about the session the route is bound to.
    async fn compaction(
        &self,
        route: &Route,
        body: &[u8],
        _handle: Option<&subc_client_rs::ModuleHandle>,
    ) -> Result<Value, Refusal> {
        let (method, params) = wire::decode(body)?;
        let session = &route.session;
        let answer = match method.as_str() {
            ops::COMPACTION_SETUP => {
                let setup = self.module.setup(route.clone(), wire::params(params)?);
                #[cfg(feature = "managed-settings")]
                if setup.is_ok() {
                    if let (Some(handle), Some(project), Some(loader)) = (
                        _handle,
                        route.project.as_ref(),
                        self.module.config().loader(),
                    ) {
                        loader.refresh_project_config(handle, &project.id);
                    }
                }
                to_value(setup)
            }
            ops::COMPACTION_NOTICE => to_value(self.module.notice(
                session,
                decode_entry_notice(&session.session, body, params)?,
            )),
            ops::COMPACTION_RIDE => {
                to_value(self.module.ride(session, wire::params(params)?).await)
            }
            other => return Err(Refusal::unknown_method(other)),
        };
        answer.map_err(refusal)
    }

    /// `role.describe` or `tool.catalog`, by name in the role's
    /// `{name, arguments}` envelope; `None` for any other name.
    async fn role_op(
        &self,
        route: &Route,
        call: &ToolCallRequest,
        _handle: Option<&subc_client_rs::ModuleHandle>,
    ) -> Option<Result<Vec<u8>, Refusal>> {
        let answer = match call.name.as_str() {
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
                    .inspect_err(|error| {
                        // The message can quote the request, so it's cut.
                        let error: String = format!("{error:?}").chars().take(400).collect();
                        tracing::warn!(
                            session = %route.session.session,
                            harness = %route.session.harness,
                            %error,
                            "ck-mc: tool.catalog: refused; the runner can't start or refresh this session"
                        );
                    })
            }
            _ => return None,
        };
        Some(answer.map_err(crate::catalog::CatalogError::into_refusal))
    }

    /// An op on a route that declared no role: only the two role ops.
    async fn discovery(
        &self,
        route: &Route,
        body: &[u8],
        handle: Option<&subc_client_rs::ModuleHandle>,
    ) -> Result<Vec<u8>, Refusal> {
        let call = tool_call(body)?;
        self.discovery_call(route, &call, handle).await
    }

    async fn discovery_call(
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

    async fn stop_session(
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

    /// [`Handler::tool_at`] for a call received at `Instant::now()`.
    #[cfg(test)]
    async fn tool(&self, route: &Route, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        self.tool_at(route, body, Instant::now(), None).await
    }

    /// An op on a `tool-provider/v1` route: a role op by name, or a model's
    /// call to one of the `ctx_*` tools about the session the route is bound
    /// to, answered with its tool result. `arrived` is when the transport
    /// received the call.
    async fn tool_at(
        &self,
        route: &Route,
        body: &[u8],
        arrived: Instant,
        handle: Option<&subc_client_rs::ModuleHandle>,
    ) -> Result<Vec<u8>, Refusal> {
        let call = tool_call(body)?;
        if call.name == cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION {
            return self.stop_session(Some(route), &call).await;
        }
        if let Some(answer) = self.role_op(route, &call, handle).await {
            return answer;
        }
        self.session_tool(route, call, body, arrived).await
    }

    /// A hook op (`step-transform-provider/v2`). A hook concerns the session
    /// its route is bound to; a route bound to no session answers discovery
    /// only.
    async fn hook(&self, route: &Route, body: &[u8]) -> Result<Value, Refusal> {
        let (method, params) = wire::decode(body)?;
        match method.as_str() {
            // A runner handed a plan naming ck-mc checks this before it routes
            // a hook here, and refuses the provider when an op is missing.
            step::ops::ROLE_DESCRIBE => Ok(step_describe()),
            step::ops::TRANSFORM_DECLARE => {
                let request: DeclareRequest = wire::params(params)?;
                let preset = request.preset.as_deref().unwrap_or("head");
                let declaration = declare(preset).ok_or_else(|| Refusal::unknown_preset(preset))?;
                Ok(serde_json::to_value(declaration).expect("answers serialize"))
            }
            step::ops::TRANSFORM_HOOK => {
                let call: HookCall = wire::params(params)?;
                // step-transform-provider/v2: a hook concerns the session its
                // route is bound to, whatever the body names; an unbound route
                // answers discovery only.
                if route.session.harness == MODULE_LEVEL_HARNESS {
                    return Err(Refusal::new(
                        codes::ROUTE_UNBOUND,
                        "transform.hook needs a route bound to the session",
                        None,
                    ));
                }
                let session = route.session.clone();
                let answer = match crate::pre_user::person_blocks(&call.subject) {
                    Some((blocks, at_ms)) => {
                        // The runner's clock when it sends one, so a
                        // commit's age in the hint counts to when the
                        // message was written; ck-mc's own otherwise.
                        let addition = self
                            .module
                            .pre_user(&session, &blocks.join("\n"), at_ms.unwrap_or_else(now_ms))
                            .await;
                        hook_answer(addition, blocks.len())
                    }
                    _ => HookAnswer::Pass,
                };
                Ok(serde_json::to_value(answer).expect("answers serialize"))
            }
            other => Err(Refusal::unknown_method(other)),
        }
    }
}

/// The bind harness a runner declares on a route bound to no session: a
/// hook route opened for discovery.
const MODULE_LEVEL_HARNESS: &str = "runner";

/// ck-mc's description of the build, never of a session: the tool-provider
/// answer (with its `compacting-preflight/v1` capability) plus the
/// step-transform and compaction majors. Core reads one route's answer while
/// it composes a plan; a runner's check reads only the major it needs and
/// ignores the rest.
fn step_describe() -> Value {
    let mut answer: Value = crate::catalog::role_describe_bytes()
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({"majors": [], "implementation_version": crate::version_line()}));
    let step_major = step::describe::Major::new(
        step::PROVIDES,
        step::REQUIRED_OPS
            .iter()
            .map(|op| (*op).to_owned())
            .collect(),
        "alpha",
    );
    if let Some(majors) = answer.get_mut("majors").and_then(Value::as_array_mut) {
        majors.push(serde_json::to_value(step_major).expect("answers serialize"));
        majors.push(json!({
            "version": COMPACTION_PROVIDES,
            "ops": [ops::COMPACTION_SETUP, ops::COMPACTION_NOTICE, ops::COMPACTION_RIDE],
            "stability": "alpha",
        }));
    }
    answer
}

/// A route to ck-mc's own management surface from a module the daemon
/// attests, not for the app reads: core reading the declarations it composes
/// a plan from. It may be scoped (core binds it under the head's scope) and
/// may name a role; it serves discovery only, so neither widens anything.
fn module_discovery(request: &RouteBindRequest) -> bool {
    matches!(
        &request.target,
        RouteTarget::ManagementSurface { module_id } if module_id == crate::MODULE_ID
    ) && matches!(request.principal, Some(Principal::Reserved { .. }))
        && !request
            .role_versions
            .as_ref()
            .is_some_and(|roles| roles.contains_key(crate::app_read::ROLE.0))
}

/// What ck-mc subscribes to for a preset: `pre_user` with `append` for
/// presets that get memory hints, with ck-mc's budget, passing on any failure
/// so a message is never held up. Nothing for the rest. `None` for a preset
/// ck-mc does not know.
///
/// A running session's frozen plan may still name the wider subscription of
/// earlier builds (`prepend` as well, and a `prepend`-only one for workers).
/// The runner refuses to refresh such a plan as `plan_stale`, and prefrontal
/// then composes a new plan from this declaration instead of resending the
/// old one.
fn declare(preset: &str) -> Option<Declaration> {
    let features = crate::preset::features(preset)?;
    let budget = u64::try_from(PRE_USER_BUDGET.as_millis()).unwrap_or(u64::MAX);
    let subscriptions = if features.auto_memory {
        vec![
            DeclaredSubscription::new(Hook::PreUser, vec![Op::Append], budget)
                .with_on_unavailable(OnUnavailable::Pass),
        ]
    } else {
        Vec::new()
    };
    Some(Declaration::new(subscriptions))
}

/// The hook answer for an addition: the hint after the last block.
fn hook_answer(addition: Addition, blocks: usize) -> HookAnswer {
    let last = u32::try_from(blocks.saturating_sub(1)).unwrap_or(u32::MAX);
    match addition.append {
        Some(text) => HookAnswer::Ops {
            ops: vec![Operation::Append {
                block: last,
                text,
                note: None,
            }],
        },
        None => HookAnswer::Pass,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The role's `{name, arguments}` envelope.
fn tool_call(body: &[u8]) -> Result<ToolCallRequest, Refusal> {
    serde_json::from_slice(body)
        .map_err(|error| Refusal::invalid_params("", format!("not a tool call: {error}")))
}

fn bound_tool_refusal(mut refusal: Refusal) -> Refusal {
    refusal.message = crate::tool_output::bounded(refusal.message);
    refusal
}

pub(crate) async fn lab_tool(
    body: &[u8],
    lab: Arc<crate::dreamer::lab::Lab>,
    discovery: bool,
) -> Result<Vec<u8>, Refusal> {
    let task = lab.clone();
    dreamer_tool(
        body,
        lab.tools(),
        discovery,
        || lab.note_tool_call(),
        move |name, args| async move { task.tool(&name, args).await },
    )
    .await
}

pub(crate) async fn keeper_tool(
    body: &[u8],
    keeper: Arc<keeper_tools::Attempt>,
    route: &Route,
    discovery: bool,
    keeper_read: &mut Option<Arc<KeeperReadTiming>>,
) -> Result<Vec<u8>, Refusal> {
    let task = keeper.clone();
    dreamer_tool(
        body,
        keeper.definitions(),
        discovery,
        || {},
        move |name, args| {
            if matches!(
                name.as_str(),
                "history_search" | "history_read" | "memory_search"
            ) {
                *keeper_read = Some(Arc::new(KeeperReadTiming::default()));
            }
            let timing = keeper_read.clone();
            async move { task.tool(&route.session, &name, args, timing).await }
        },
    )
    .await
}

async fn dreamer_tool<F: std::future::Future<Output = Result<String, String>>>(
    body: &[u8],
    definitions: &[Value],
    discovery: bool,
    called: impl FnOnce(),
    dispatch: impl FnOnce(String, Value) -> F,
) -> Result<Vec<u8>, Refusal> {
    use cortexkit_role_tool_provider::{call, errors, ops};
    let request = tool_call(body)?;
    match request.name.as_str() {
        ops::ROLE_DESCRIBE => {
            return crate::catalog::role_describe_bytes()
                .map_err(crate::catalog::CatalogError::into_refusal)
        }
        ops::TOOL_CATALOG => {
            return crate::catalog::lab_answer_bytes(&request.arguments, definitions)
                .map_err(crate::catalog::CatalogError::into_refusal)
        }
        name if discovery => {
            return Err(Refusal::new(
                codes::UNKNOWN_ROUTE_ROLE,
                format!("{name} needs a tool-provider route"),
                None,
            ))
        }
        _ => {}
    }
    called();
    if fork_call(body, &request.name)? {
        return Err(Refusal::new(
            "not_permitted",
            "Lab tools are not available on forks.",
            None,
        ));
    }
    let definition = definitions
        .iter()
        .find(|definition| definition["name"].as_str() == Some(&request.name))
        .ok_or_else(|| {
            let error = errors::unknown_tool(&request.name);
            Refusal::new(&error.code, error.message, None)
        })?;
    if let Some(pin) =
        call::check_call(&request).map_err(|e| Refusal::new(&e.code, e.message, e.detail))?
    {
        if definition["schema_digest"].as_str() != Some(&pin.schema_digest) {
            return Err(Refusal::new(
                errors::TOOL_SCHEMA_CHANGED,
                "the lab tool schema does not match its pin",
                None,
            ));
        }
        if definition["semantics"].as_u64() != Some(pin.semantics) {
            return Err(Refusal::new(
                errors::TOOL_SEMANTICS_CHANGED,
                "the lab tool does not match its pinned semantics",
                None,
            ));
        }
    }
    let (text, is_error) = match dispatch(request.name, request.arguments).await {
        Ok(text) => (text, false),
        Err(error) => (error, true),
    };
    let mut result = ToolResult::new(vec![ContentPart::text(crate::tool_output::bounded(text))]);
    if is_error {
        result.is_error = Some(true);
    }
    Ok(serde_json::to_vec(&result).expect("lab tool result serializes"))
}

fn local_lab_caller(request: &RouteBindRequest) -> bool {
    use subc_protocol::peer::ObservedPeerStatus;
    let observed = request.peer.observed_peer.as_ref();
    matches!(request.principal, Some(Principal::Direct))
        && matches!(request.call_mode, subc_client_rs::CallMode::Classic)
        && request.scope.is_none()
        && observed.is_some_and(|peer| {
            matches!(peer.status, ObservedPeerStatus::Observed)
                && local_lab_user().is_some_and(|uid| peer.uid == Some(uid))
        })
}

#[cfg(unix)]
fn local_lab_user() -> Option<u32> {
    Some(nix::unistd::geteuid().as_raw())
}

#[cfg(not(unix))]
fn local_lab_user() -> Option<u32> {
    None
}

/// Whether a call to `tool` carries a well-formed `fork_id`, refusing a
/// malformed one and a marked call to a tool the catalog does not mark
/// read-only.
fn fork_call(body: &[u8], tool: &str) -> Result<bool, Refusal> {
    use cortexkit_role_tool_provider::call;
    let body: Value = serde_json::from_slice(body)
        .map_err(|error| Refusal::invalid_params("", format!("not a tool call: {error}")))?;
    let refused =
        |error: subc_protocol::ErrorBody| Refusal::new(&error.code, error.message, error.detail);
    let read_only = crate::catalog::definition()
        .tool(tool)
        .is_some_and(|definition| definition.read_only);
    call::check_fork_call(&body, tool, read_only, false).map_err(refused)?;
    Ok(call::fork_id(&body).map_err(refused)?.is_some())
}

fn to_value<T: Serialize>(result: Result<T, ModuleError>) -> Result<Value, ModuleError> {
    result.map(|answer| serde_json::to_value(answer).expect("answers serialize"))
}

fn refusal(error: ModuleError) -> Refusal {
    match error {
        ModuleError::UnknownSession => Refusal::unknown_session(),
        ModuleError::UnknownPreset(preset) => Refusal::unknown_preset(&preset),
        ModuleError::UnknownTool(name) => {
            let error = cortexkit_role_tool_provider::errors::unknown_tool(&name);
            Refusal::new(&error.code, error.message, None)
        }
        ModuleError::Gated(gated) => gated.refusal(),
        other => Refusal::new("internal", format!("{other:?}"), None),
    }
}

#[async_trait]
impl ModuleHandler for Handler {
    fn request_pools(&self) -> subc_client_rs::RequestPools {
        crate::user_commands::delete_approval::request_pools()
    }

    async fn health(&self) -> subc_client_rs::HealthReport {
        self.module.health(self.bus.as_deref())
    }

    /// With managed settings, ck-mc declares its user settings to the
    /// daemon ([`crate::config::managed`]); otherwise it declares nothing
    /// and reads its files.
    #[cfg(feature = "managed-settings")]
    fn config_declaration(&self) -> Option<subc_client_rs::config::ConfigDeclareRequest> {
        self.module.config().loader()?.config_declaration()
    }

    #[cfg(feature = "managed-settings")]
    async fn config_review(
        &self,
        request: subc_client_rs::config::ConfigReviewRequest,
    ) -> subc_client_rs::config::ConfigReviewReply {
        match self.module.config().loader() {
            Some(loader) => loader.config_review(&request),
            None => subc_client_rs::config::ConfigReviewReply::new(
                vec![],
                vec![subc_client_rs::config::ConfigReviewRefusal::new(
                    "value_invalid",
                    vec![],
                    vec!["this ck-mc runs on fixed settings".into()],
                )],
            ),
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn config_apply(
        &self,
        view: subc_client_rs::config::ConfigView,
    ) -> Result<(), Vec<String>> {
        match self.module.config().loader() {
            Some(loader) => loader.config_apply(&view),
            None => Err(vec!["this ck-mc runs on fixed settings".into()]),
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn config_files(&self) {
        if let Some(loader) = self.module.config().loader() {
            loader.config_files();
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn on_config_state(&self, state: subc_client_rs::config::ConfigState) {
        if let Some(loader) = self.module.config().loader() {
            loader.on_config_state(&state);
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn on_config_error(&self, error: subc_client_rs::config::ConfigError) {
        if let Some(loader) = self.module.config().loader() {
            loader.on_config_error(&error);
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn on_project_config_error(
        &self,
        project_id: String,
        error: subc_client_rs::config::ConfigError,
    ) {
        if let Some(loader) = self.module.config().loader() {
            loader.on_project_config_error(project_id, error);
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn on_project_config_state(
        &self,
        project_id: String,
        state: subc_client_rs::config::ConfigState,
    ) {
        if let Some(loader) = self.module.config().loader() {
            loader.on_project_config_state(&project_id, &state);
        }
    }

    /// Record the daemon's bind before serving anything from the route. A
    /// classic session route takes the attested runner and bound session;
    /// a program route takes no chat identity from its opener.
    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        let session = (request.call_mode != CallMode::Codemode
            && request.identity.harness != MODULE_LEVEL_HARNESS
            && !request.identity.session.is_empty())
        .then(|| request.identity.session.clone());
        let caller = match &request.principal {
            Some(Principal::Reserved { module_id }) => Some(module_id.clone()),
            _ => None,
        };
        self.answer_routes
            .lock()
            .expect("answer routes")
            .insert(request.handle.channel, AnswerRoute { session, caller });
        self.bound
            .lock()
            .expect("bound routes")
            .remove(&request.handle.channel);
        self.program_routes
            .lock()
            .expect("program routes")
            .remove(&request.handle.channel);
        self.app_bound
            .lock()
            .expect("app routes")
            .remove(&request.handle.channel);
        self.context_bound
            .lock()
            .expect("context routes")
            .remove(&request.handle.channel);
        self.agent_data_bound
            .lock()
            .expect("agent-data routes")
            .remove(&request.handle.channel);
        self.switch_bound
            .lock()
            .expect("harness switch routes")
            .remove(&request.handle.channel);
        self.import_bound
            .lock()
            .expect("import routes")
            .remove(&request.handle.channel);
        // Dropping a watch's sender ends its stream.
        self.switch_watches
            .lock()
            .expect("harness switch watches")
            .retain(|(channel, _), _| *channel != request.handle.channel);
        self.command_bound
            .lock()
            .expect("command routes")
            .remove(&request.handle.channel);
        self.pack_preview_bound
            .lock()
            .expect("pack preview routes")
            .remove(&request.handle.channel);
        self.catalog_consumer_bound
            .lock()
            .expect("catalog consumer routes")
            .remove(&request.handle.channel);
        self.local_lab_routes
            .lock()
            .expect("lab command routes")
            .remove(&request.handle.channel);
        self.restore_here_routes.rebind(request.handle.channel);
        self.flow_bound
            .lock()
            .expect("flow routes")
            .remove(&request.handle.channel);
        match &request.call_mode {
            CallMode::Unknown(mode) => {
                return BindDecision::reject(
                    "unknown_call_mode",
                    format!("Unknown call mode {mode:?}."),
                );
            }
            CallMode::Codemode => return self.bind_program(request),
            CallMode::Classic | CallMode::Flow => {}
        }
        // A route to the catalog consumer service is judged by its caller
        // alone, Entorhinal, and reaches the two consumer operations and
        // nothing else.
        if catalog_consumer_route(request) {
            return match catalog_consumer_admission(request) {
                Ok(()) => {
                    self.catalog_consumer_bound
                        .lock()
                        .expect("catalog consumer routes")
                        .insert(request.handle.channel);
                    BindDecision::accept()
                }
                Err(refusal) => {
                    tracing::warn!(
                        target = ?request.target,
                        principal = ?request.principal,
                        "ck-mc refused a catalog consumer route at bind: only reserved:entorhinal may open one"
                    );
                    BindDecision::reject(refusal.code, refusal.message)
                }
            };
        }
        // First: a route to the harness switch service is judged by its
        // caller alone, whatever scope it was opened under, and reaches that
        // service and nothing else.
        if harness_switch_route(request) {
            return match harness_switch_admission(request) {
                Ok(()) => {
                    self.switch_bound
                        .lock()
                        .expect("harness switch routes")
                        .insert(request.handle.channel);
                    BindDecision::accept()
                }
                Err(refusal) => {
                    tracing::warn!(
                        target = ?request.target,
                        principal = ?request.principal,
                        "ck-mc refused a harness switch route at bind: only reserved:prefrontal may open one"
                    );
                    BindDecision::reject(refusal.code, refusal.message)
                }
            };
        }
        // Import checks the daemon's principal and its attestation of the
        // local desktop app. The generic app path also admits relays, and the
        // flow path serves different operations.
        if import_route(request) {
            return match import_admission(request) {
                Ok(caller) => {
                    self.import_bound
                        .lock()
                        .expect("import routes")
                        .insert(request.handle.channel, caller);
                    BindDecision::accept()
                }
                Err(refusal) => BindDecision::reject(refusal.code, refusal.message),
            };
        }
        // Then: a route bound under a flow's scope reaches the flow
        // operations and nothing else, on any surface, so it is never judged
        // as a runner's, an app's or a command caller's route.
        if request.call_mode == CallMode::Flow
            || crate::docs_proposals::flow::flow_scoped(request.scope.as_ref())
        {
            self.flow_bound.lock().expect("flow routes").insert(
                request.handle.channel,
                FlowRoute {
                    principal: request.principal.clone(),
                    scope: request.scope.clone(),
                },
            );
            return BindDecision::accept();
        }
        if matches!(&request.target, RouteTarget::ManagementSurface { module_id } if module_id == crate::MODULE_ID)
        {
            let restore_here = self.restore_here_routes.bind(request);
            // Bind before command and discovery admission: this connection
            // may preview a pack, not exercise any other management privilege.
            if cortexkit_role_agent_data::caller_admitted(&principal_text(
                request.principal.as_ref(),
            )) {
                self.pack_preview_bound
                    .lock()
                    .expect("pack preview routes")
                    .insert(request.handle.channel);
                return BindDecision::accept();
            }
            let principal = request.principal.clone().unwrap_or(Principal::Unverified);
            self.command_bound
                .lock()
                .expect("command routes")
                .insert(request.handle.channel, principal.clone());
            if local_lab_caller(request) {
                self.local_lab_routes
                    .lock()
                    .expect("lab command routes")
                    .insert(request.handle.channel);
                // Admitting a local test command neither creates a session
                // nor bypasses the other command admissions.
                return BindDecision::accept();
            }
            // An ordinary local program needs only the restore inventory,
            // not an app attestation or any of the app's read privileges.
            // The Alfonso app never asks for it and is refused below, where
            // the route is opened: a client keeps an open route, so an app
            // whose mark comes a moment later would be refused on it for good.
            if restore_here && request.identity.harness != "alfonso-desktop" {
                if let Err(refusal) = app_admission(request) {
                    self.restore_here_routes
                        .refuse_others(request.handle.channel, refusal);
                    return BindDecision::accept();
                }
            }
            if cortexkit_role_user_commands::check_admission(&principal, false, false).is_ok() {
                self.bound.lock().expect("bound routes").insert(
                    request.handle.channel,
                    Bound {
                        route: Route {
                            session: SessionRef::new(
                                "",
                                MODULE_LEVEL_HARNESS,
                                request.identity.session.clone(),
                            ),
                            project: None,
                            workdir: None,
                            agent_id: None,
                        },
                        role: RouteRole::Hooks,
                        lab_scope: false,
                    },
                );
                return BindDecision::accept();
            }
        }
        // First: app admission below takes every other internal-service
        // route and would judge Entorhinal as an app caller. When this build
        // does not serve agent moves (the `agent-data` service is off), an
        // agent-data route goes on like a route to any service ck-mc does
        // not declare, and is refused the same way.
        if self.module.agent_data_enabled() && agent_data_route(request) {
            return match agent_data_admission(request) {
                Ok(caller) => {
                    self.agent_data_bound
                        .lock()
                        .expect("agent-data routes")
                        .insert(request.handle.channel, caller);
                    BindDecision::accept()
                }
                Err(error) => {
                    tracing::warn!(
                        target = ?request.target,
                        principal = ?request.principal,
                        "ck-mc refused an agent-data route at bind: only reserved:entorhinal may open one"
                    );
                    BindDecision::reject(error.code.as_str(), error.message)
                }
            };
        }
        if matches!(&request.target, RouteTarget::InternalService { service_id, .. } if service_id == crate::context_read::ROLE.0)
            || request
                .role_versions
                .as_ref()
                .is_some_and(|roles| roles.contains_key(crate::context_read::ROLE.0))
        {
            return match context_admission(request) {
                Ok(()) => {
                    self.context_bound
                        .lock()
                        .expect("context routes")
                        .insert(request.handle.channel);
                    BindDecision::accept()
                }
                Err(error) => BindDecision::reject(error.code, error.message),
            };
        }
        if matches!(
            &request.target,
            RouteTarget::InternalService { .. } | RouteTarget::ManagementSurface { .. }
        ) || request
            .role_versions
            .as_ref()
            .is_some_and(|roles| roles.contains_key(crate::app_read::ROLE.0))
        {
            return match app_admission(request) {
                Ok(caller) => {
                    caller.log_bind();
                    self.app_bound
                        .lock()
                        .expect("app routes")
                        .insert(request.handle.channel, caller);
                    BindDecision::accept()
                }
                // Core composes a session's plan before the session exists, so
                // it reads ck-mc's step-transform declaration over ck-mc's own
                // management surface (step-transform-provider/v2 allows a
                // declaration on a module route). An attested module that is
                // not admitted as an app gets discovery only: `role.describe` and
                // `transform.declare`, never a hook or an app read.
                Err(_) if module_discovery(request) => {
                    self.bound.lock().expect("bound routes").insert(
                        request.handle.channel,
                        Bound {
                            route: Route {
                                session: SessionRef::new(
                                    "",
                                    MODULE_LEVEL_HARNESS,
                                    request.identity.session.clone(),
                                ),
                                project: None,
                                workdir: None,
                                agent_id: None,
                            },
                            role: RouteRole::Hooks,
                            lab_scope: false,
                        },
                    );
                    BindDecision::accept()
                }
                Err(error) => {
                    tracing::warn!(
                        target = ?request.target,
                        principal = ?request.principal,
                        role_versions = ?request.role_versions,
                        scoped = request.scope.is_some(),
                        harness = %request.identity.harness,
                        code = %error.code,
                        "ck-mc refused a route at bind"
                    );
                    BindDecision::reject(error.code, error.message)
                }
            };
        }
        let Some(Principal::Reserved { module_id }) = &request.principal else {
            return BindDecision::reject(
                codes::UNATTESTED_RUNNER,
                "ck-mc serves sessions only to a runner the daemon attests",
            );
        };
        let Some(role) = RouteRole::declared(request.role_versions.as_ref()) else {
            return BindDecision::reject(
                codes::UNKNOWN_ROUTE_ROLE,
                "open the route for exactly one of compaction-provider/v2, tool-provider/v1 or step-transform-provider/v2",
            );
        };
        // Hook and tool routes may open unbound, for discovery only: a hook
        // route for `role.describe` and `transform.declare`, a tool route for
        // `role.describe` and `tool.catalog` (core lists a head's tools that
        // way when the head registered no session). A compaction route always
        // concerns the session it is bound to.
        if matches!(role, RouteRole::Compaction) && request.identity.harness == MODULE_LEVEL_HARNESS
        {
            return BindDecision::reject(
                codes::ROUTE_UNBOUND,
                "compaction routes must be bound to a session",
            );
        }
        let project =
            request
                .scope
                .as_ref()
                .and_then(|scope| match (&scope.project_id, &scope.workdir) {
                    (Some(id), Some(root)) => Some(Project {
                        id: id.clone(),
                        root: root.clone(),
                    }),
                    _ => None,
                });
        let route = Route {
            session: SessionRef::new(
                module_id.clone(),
                request.identity.harness.clone(),
                request.identity.session.clone(),
            ),
            project,
            workdir: request
                .scope
                .as_ref()
                .and_then(|scope| scope.workdir.clone()),
            agent_id: request
                .scope
                .as_ref()
                .and_then(|scope| scope.attributes.agent_id.clone()),
        };
        let lab_scope = request.scope.as_ref().is_some_and(|scope| {
            matches!(&scope.owner,
            Principal::Reserved { module_id } if module_id == crate::MODULE_ID)
        });
        let classic_chat = role == RouteRole::Tools
            && request.call_mode == CallMode::Classic
            && route.session.harness != MODULE_LEVEL_HARNESS
            && !route.session.session.is_empty();
        if let Some(scope) = request
            .scope
            .as_ref()
            .filter(|scope| classic_chat && scope.kind == ScopeKind::Head && scope.owner_authorized)
        {
            let scope = ScopeParent::new(scope.owner.clone(), &scope.scope_ref, scope.scope_epoch);
            self.program_routes.lock().expect("program routes").insert(
                request.handle.channel,
                ProgramBinding {
                    handle: request.handle,
                    kind: ProgramRoute::Head {
                        scope,
                        route: Box::new(route.clone()),
                        live: false,
                    },
                },
            );
        }
        self.bound.lock().expect("bound routes").insert(
            request.handle.channel,
            Bound {
                route,
                role,
                lab_scope,
            },
        );
        BindDecision::accept()
    }

    async fn on_bound(&self, handle: &RouteHandle) {
        if let Some(ProgramBinding {
            kind: ProgramRoute::Head { live, .. },
            ..
        }) = self
            .program_routes
            .lock()
            .expect("program routes")
            .get_mut(&handle.channel)
            .filter(|binding| binding.handle == *handle)
        {
            *live = true;
        }
    }

    async fn on_route_gone(&self, handle: &RouteHandle) {
        self.restore_here_routes.gone(handle);
        let mut routes = self.program_routes.lock().expect("program routes");
        if routes
            .get(&handle.channel)
            .is_some_and(|binding| binding.handle == *handle)
        {
            routes.remove(&handle.channel);
        }
    }

    async fn check_resume(
        &self,
        _handle: &subc_client_rs::ModuleHandle,
    ) -> Result<(), subc_client_rs::ResumeRefused> {
        // A new daemon connection has no live routes from the old connection.
        self.program_routes.lock().expect("program routes").clear();
        self.restore_here_routes.clear();
        Ok(())
    }

    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let started = Instant::now();
        let channel = ctx.route_handle().channel;
        let mut keeper_read = None;
        let outcome = match self
            .routed(
                channel,
                &body,
                crate::user_commands::delete_approval::Check::Daemon(&ctx),
            )
            .await
        {
            Some(answer) => answer,
            None => {
                self.handle_non_command(&ctx, &body, started, &mut keeper_read)
                    .await
            }
        };
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_millis(500) && !matches!(outcome, HandlerOutcome::Streamed) {
            let timings = keeper_read.as_deref().and_then(KeeperReadTiming::durations);
            let routes = self.answer_routes.lock().expect("answer routes");
            let slots = handler_slots(&ctx.module_handle().request_pool_snapshots());
            log_slow_answer(elapsed, &body, routes.get(&channel), &slots, timings);
        }
        outcome
    }
}

impl Handler {
    async fn chat_erase(&self, channel: u16, body: &[u8]) -> Option<HandlerOutcome> {
        if crate::user_commands::method(body).as_deref() != Some(crate::module::chat_erase::METHOD)
        {
            return None;
        }
        let principal = self
            .command_bound
            .lock()
            .expect("command routes")
            .get(&channel)
            .cloned();
        let pack_route = self
            .pack_preview_bound
            .lock()
            .expect("pack preview routes")
            .contains(&channel);
        if principal.is_none() && !pack_route {
            return None;
        }
        if !crate::harness_switch::admitted(principal.as_ref()) {
            return Some(refusal_outcome(Refusal::new(
                "caller_forbidden",
                "Only reserved:prefrontal may erase a Magic Context chat.",
                None,
            )));
        }
        let answer = match wire::decode(body).and_then(|(_, params)| wire::params(params)) {
            Ok(request) => self.module.erase_chat(request).await,
            Err(error) => Err(error),
        };
        Some(match answer {
            Ok(result) => HandlerOutcome::Response(crate::app_read::result_bytes(result)),
            Err(error) => refusal_outcome(error),
        })
    }

    /// `attribution.read` on a route to ck-mc's management surface: the page
    /// for `reserved:astrocyte`, `caller_not_admitted` for every other caller
    /// before the params are read ([`crate::attribution::read`]). `None` for
    /// another method, or a route to anything but the management surface.
    fn attribution_read(&self, channel: u16, body: &[u8]) -> Option<HandlerOutcome> {
        use crate::attribution::read;
        if !read::requested(body) {
            return None;
        }
        // Every route to the management surface records its caller at bind.
        let principal = self
            .command_bound
            .lock()
            .expect("command routes")
            .get(&channel)
            .cloned()?;
        let answer =
            read::admit(&principal).and_then(|()| read::handle(self.module.store_db(), body));
        Some(match answer {
            Ok(reply) => HandlerOutcome::Response(
                serde_json::to_vec(&reply).expect("attribution pages serialize"),
            ),
            Err(error) => match error.detail {
                Some(detail) => HandlerOutcome::ErrorWithDetail {
                    code: error.code,
                    message: error.message,
                    detail,
                },
                None => HandlerOutcome::Error {
                    code: error.code,
                    message: error.message,
                },
            },
        })
    }

    #[cfg(test)]
    async fn command(
        &self,
        channel: u16,
        body: &[u8],
    ) -> Option<Result<Value, subc_protocol::ErrorBody>> {
        self.command_with_check(
            channel,
            body,
            crate::user_commands::delete_approval::Check::NoRoute,
        )
        .await
    }

    async fn command_with_check(
        &self,
        channel: u16,
        body: &[u8],
        check: crate::user_commands::delete_approval::Check<'_>,
    ) -> Option<Result<Value, subc_protocol::ErrorBody>> {
        let principal = self
            .command_bound
            .lock()
            .expect("command routes")
            .get(&channel)
            .cloned();
        if let Some(principal) = principal {
            if let Some(id) = crate::user_commands::dreamer::lab_requested(body) {
                let local = self
                    .local_lab_routes
                    .lock()
                    .expect("lab command routes")
                    .contains(&channel);
                let result = if local && id == crate::user_commands::dreamer::SUMMARY_LAB {
                    self.module.summary_lab_command(body).await
                } else if local {
                    self.module.lab_command(body).await
                } else {
                    Err(subc_protocol::ErrorBody::new(
                        "caller_not_admitted",
                        format!("{id} requires an unscoped local owner connection"),
                    ))
                };
                return Some(result);
            }
            // Other management consumers retain their existing operations.
            // Command params are decoded only after admitting the daemon's
            // recorded caller for this route.
            let admitted =
                cortexkit_role_user_commands::check_admission(&principal, false, false).is_ok();
            let method = crate::user_commands::method(body);
            if method.as_deref() == Some(crate::diagnostics_findings::OP) {
                return Some(Err(crate::diagnostics_findings::flow_required()));
            }
            let command = method.map_or(admitted, |method| method.starts_with("commands."));
            if command {
                return Some(
                    self.module
                        .command_request_with_check(&principal, body, check)
                        .await,
                );
            }
        }
        None
    }

    async fn handle_non_command(
        &self,
        ctx: &RequestCtx,
        body: &[u8],
        arrived: Instant,
        keeper_read: &mut Option<Arc<KeeperReadTiming>>,
    ) -> HandlerOutcome {
        // Before any other route: a harness switch request never reaches a
        // session, app or context handler.
        if let Some(outcome) = self.harness_switch_watch(ctx, body).await {
            return outcome;
        }
        if let Some(answer) = self.harness_switch(ctx.route_handle().channel, body).await {
            return match answer {
                Ok(answer) => {
                    HandlerOutcome::Response(crate::harness_switch::result_bytes(&answer))
                }
                Err(refusal) => refusal_outcome(refusal),
            };
        }
        // Before any other route: a move's request never reaches a session,
        // app or context handler.
        if let Some(answer) = self.agent_data(ctx.route_handle().channel, body).await {
            return match answer {
                Ok(reply) => HandlerOutcome::Response(agent_data_result(reply)),
                Err(refusal) => match refusal.detail {
                    Some(detail) => HandlerOutcome::ErrorWithDetail {
                        code: refusal.code.as_str().to_owned(),
                        message: refusal.message,
                        detail,
                    },
                    None => HandlerOutcome::Error {
                        code: refusal.code.as_str().to_owned(),
                        message: refusal.message,
                    },
                },
            };
        }
        let context = self
            .context_bound
            .lock()
            .expect("context routes")
            .contains(&ctx.route_handle().channel);
        let caller = self
            .app_bound
            .lock()
            .expect("app routes")
            .get(&ctx.route_handle().channel)
            .cloned();
        let result = if context {
            self.module
                .context_read()
                .read(body)
                .await
                .map(|value| HandlerOutcome::Response(crate::app_read::result_bytes(value)))
        } else if let Some(caller) = caller {
            self.app(ctx, body, caller).await
        } else {
            self.dispatch_at_with_timing(
                ctx.route_handle().channel,
                body,
                arrived,
                Some(&ctx.module_handle()),
                Some(ctx.route_handle()),
                keeper_read,
            )
            .await
            .map(HandlerOutcome::Response)
        };
        match result {
            Ok(answer) => answer,
            Err(refusal) => match refusal.detail {
                Some(detail) => HandlerOutcome::ErrorWithDetail {
                    code: refusal.code,
                    message: refusal.message,
                    detail,
                },
                None => HandlerOutcome::Error {
                    code: refusal.code,
                    message: refusal.message,
                },
            },
        }
    }
}

/// The body of an Error frame on an already-open route. The SDK now names
/// route death separately, but ck-mc still reports the same code and detail.
pub trait EstablishedRefusal {
    fn established_refusal(&self) -> Option<&subc_protocol::ErrorBody>;
}

impl EstablishedRefusal for subc_client_rs::CallError {
    fn established_refusal(&self) -> Option<&subc_protocol::ErrorBody> {
        match self {
            Self::Module(body) => Some(body),
            Self::RouteDead(body) => Some(body),
            _ => None,
        }
    }
}

impl EstablishedRefusal for subc_client_rs::SubscriptionEnd {
    fn established_refusal(&self) -> Option<&subc_protocol::ErrorBody> {
        match self {
            Self::Error(body) | Self::RouteDead(body) => Some(body),
            _ => None,
        }
    }
}

/// A failed runner call, keeping the refusal's code when the runner refused
/// the route at bind or the call itself.
fn call_error(method: &str, error: &subc_client_rs::CallError) -> ClientError {
    let code = error
        .route_open_refusal()
        .map(|body| body.code.clone())
        .or_else(|| error.code().map(str::to_owned));
    // A runner's own refusal keeps its detail: some refusals, such as an
    // account wait, say in it when to ask again.
    let refusal = error.established_refusal();
    ClientError {
        message: match refusal {
            Some(body) => format!("{method}: Module({body:?})"),
            None => format!("{method}: {error:?}"),
        },
        code,
        detail: refusal.and_then(|body| body.detail.clone()),
        refusal_message: refusal.map(|body| body.message.clone()),
        // A request may have reached the runner when the client wrote it and
        // saw no answer (`OutcomeUnknown`), and also when a `NotSent` can't
        // prove it stayed unsent (`never_forwarded() == Some(false)`: the
        // reply channel closed after the writer took the request, or a resend
        // followed a refusal an older daemon did not mark as unsent). Both
        // count as "may have arrived" because guessing wrong costs far less
        // that way: a view the runner never received is offered again on the
        // next notice, which the runner settles, while rolling back a view
        // the runner holds queues its drops again, shows it undelivered in
        // the apps and loses its acceptance line.
        outcome_unknown: may_have_arrived(
            matches!(error, subc_client_rs::CallError::OutcomeUnknown(_)),
            error.never_forwarded(),
        ),
    }
}

fn default_root_catalog_error(method: &str, error: &subc_client_rs::CallError) -> ClientError {
    let mut failure = call_error(method, error);
    if let Some(body) = error.established_refusal() {
        if failure.is_invalid_request_field("params.default_root") {
            failure.message.clone_from(&body.message);
        }
    }
    failure
}

pub(crate) fn decode_tool_catalog(
    reply: &[u8],
) -> Result<cortexkit_role_tool_provider::catalog::CatalogAnswer, ClientError> {
    serde_json::from_slice(reply)
        .map_err(|error| ClientError::new(format!("tool.catalog answer: {error}")))
}

#[cfg(test)]
pub(crate) fn send_refusal_from_wire_for_test(body: &[u8]) -> ClientError {
    runner_refusal_from_wire_for_test(ops::SESSION_SEND, body)
}

#[cfg(test)]
pub(crate) fn runner_refusal_from_wire_for_test(method: &str, body: &[u8]) -> ClientError {
    let refusal = serde_json::from_slice(body).expect("a typed module error body");
    call_error(method, &subc_client_rs::CallError::Module(refusal))
}

/// Whether a failed call may have reached the runner, from what the client
/// reports about it: no answer to a written request (`outcome_unknown`), or
/// [`subc_client_rs::CallError::never_forwarded`] (see [`call_error`]).
fn may_have_arrived(outcome_unknown: bool, never_forwarded: Option<bool>) -> bool {
    outcome_unknown || never_forwarded == Some(false)
}

#[cfg(test)]
#[path = "transport_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
#[path = "transport_codemode_tests.rs"]
mod codemode_tests;

#[cfg(test)]
#[path = "transport_stop_session_tests.rs"]
mod stop_session_tests;

#[cfg(test)]
#[path = "transport_slow_answer_tests.rs"]
mod slow_answer_tests;

#[cfg(test)]
#[path = "transport_tool_steps_tests.rs"]
mod tool_steps_tests;

#[cfg(test)]
#[path = "transport_outcome_tests.rs"]
mod outcome_tests;

#[cfg(test)]
#[path = "transport_chat_erase_tests.rs"]
mod chat_erase_tests;
#[cfg(test)]
#[path = "transport_delete_approval_tests.rs"]
mod delete_approval_tests;
#[cfg(test)]
pub(crate) use outcome_tests::sidekick_catalog_refusal_from_wire;

#[cfg(test)]
#[path = "transport_declare_tests.rs"]
mod declare_tests;

#[cfg(all(test, feature = "managed-settings"))]
#[path = "transport_project_catalog_tests.rs"]
mod project_catalog_tests;

#[cfg(test)]
#[path = "tool_conformance_tests.rs"]
mod tool_conformance_tests;

#[cfg(test)]
#[path = "transport_media_limits_tests.rs"]
mod media_limits_tests;

#[cfg(test)]
#[path = "agent_data/transport_tests.rs"]
mod agent_data_transport_tests;

#[cfg(test)]
#[path = "harness_switch/transport_tests.rs"]
mod harness_switch_transport_tests;

#[cfg(test)]
mod config_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn broca_drain_send_follows_the_run_after_withdrawal_reports_already_started() {
        use crate::child_scopes::tests::Recorder;
        use crate::summary::account_wait::SendKind;
        use crate::summary::run::{send_and_wait_stepped, Model};
        use cortexkit_role_compaction::setup::ModelRef;
        use cortexkit_role_llm_runner::{capabilities, ops};

        let temp = tempfile::tempdir().unwrap();
        let scopes = Arc::new(ChildScopes::new("test"));
        scopes.set_publisher(Arc::new(Recorder::default()));
        let mut client = SubcRunnerClient::new(temp.path().join("no-connection"), scopes);
        let child = Child {
            session: SessionRef::new("broca", "broca", "child"),
            project_root: Some(temp.path().to_str().unwrap().into()),
        };
        let first = serde_json::from_slice::<Value>(include_bytes!(
            "../testdata/drain-planless-cache-v1/first-send.json"
        ))
        .unwrap();
        let finished = serde_json::from_slice::<Value>(include_bytes!(
            "../testdata/drain-planless-cache-v1/send-status.json"
        ))
        .unwrap();
        let run_id = "run-sid-FTMmeqKCA4DB1j0WZLKFA4";
        client.child_call_replies.extend([
            (
                "role.describe",
                json!({"capabilities": [capabilities::RETRACT, capabilities::SEND_STATUS]}),
            ),
            (ops::SESSION_SEND, first["result"].clone()),
            (ops::SESSION_RETRACT, json!("already_started")),
            (ops::SESSION_SEND_STATUS, finished["result"].clone()),
            (
                ops::RUN_RESULT,
                json!({
                    "state": "completed", "run_id": run_id,
                    "final_message": {"mid": "answer", "ordinal": 1, "text": "summary answer"}
                }),
            ),
        ]);
        let how = Model {
            model: &ModelRef::new("test", "model"),
            decision_id: "selection",
            output_tokens: 32,
            system: "system",
            deadline: tokio::time::Instant::now() + Duration::from_secs(2),
            continuation: false,
            creates_child: true,
            keep_child: false,
            cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
            plan: None,
            send: SendKind::TurnOne,
            attribution: None,
        };
        let ended = send_and_wait_stepped(&client, &child, "original", "prompt", &how, &mut None)
            .await
            .expect("an already-started withdrawal must recover the run");
        let (reply, followed) = ended.completed_with_id().unwrap();
        assert_eq!(followed, run_id);
        assert_eq!(reply.text, "summary answer");
    }

    #[tokio::test]
    async fn failed_worker_discovery_does_not_poison_an_ordinary_child_probe() {
        use crate::child_scopes::{tests::Recorder, WorkerScope, LAB_WORKER_SCOPE};
        use cortexkit_role_llm_runner::{capabilities as caps, ops};
        use subc_protocol::scope::ScopeKind;

        async fn probe(client: &SubcRunnerClient, child: &Child, name: &str) -> bool {
            match name {
                "cache_policy" => client.child_cache_policy(child).await,
                caps::SESSION_CLASS => client.child_session_class(child).await,
                caps::TEMPERATURE => client.child_temperature(child).await,
                caps::ON_SPEND_LIMIT => client.child_on_spend_limit(child).await,
                caps::PLANS => client.child_plans(child).await,
                caps::SESSION_RETENTION => client.child_session_retention(child).await.is_some(),
                caps::RUN_CANCEL => client.cancel_child_run(child, "run").await.unwrap(),
                caps::RETRACT => matches!(
                    client.retract_child_send(child, "send").await.unwrap(),
                    crate::client::ChildRetract::Retracted
                ),
                _ => unreachable!(),
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_str().unwrap();
        let child = Child {
            session: SessionRef::new("broca", "broca", "child"),
            project_root: Some(root.into()),
        };
        for name in [
            "cache_policy",
            caps::SESSION_CLASS,
            caps::TEMPERATURE,
            caps::ON_SPEND_LIMIT,
            caps::PLANS,
            caps::SESSION_RETENTION,
            caps::RUN_CANCEL,
            caps::RETRACT,
        ] {
            // Start with an empty cache for each probe: another successful probe
            // on the same runner could otherwise hide a shared-cache read.
            let scopes = Arc::new(ChildScopes::new("test"));
            let publisher = Arc::new(Recorder::default());
            publisher
                .reject_workers
                .store(true, std::sync::atomic::Ordering::Relaxed);
            scopes.set_publisher(publisher.clone());
            let mut client = SubcRunnerClient::new(temp.path().join("no-connection"), scopes);
            client.child_call_replies.extend([
                ("role.describe", json!({"capabilities": [name]})),
                (ops::RUN_CANCEL, json!("ack")),
                (ops::SESSION_RETRACT, json!("retracted")),
            ]);
            let worker = WorkerScope::new(root, "project", "run").unwrap();
            assert!(
                !LAB_WORKER_SCOPE
                    .scope(worker, probe(&client, &child, name))
                    .await,
                "{name}: the Worker probe should fail"
            );
            assert!(
                probe(&client, &child, name).await,
                "{name}: the ordinary probe should still discover the capability"
            );
            assert!(Arc::ptr_eq(
                &client.child_capabilities(),
                &client.runner_capabilities
            ));
            let syncs = publisher.syncs.lock().unwrap();
            assert_eq!(syncs.len(), 3);
            assert_eq!(syncs[0].1[0].kind, ScopeKind::Worker);
            assert!(syncs[1].1.is_empty());
            assert_eq!(syncs[2].1[0].kind, ScopeKind::Ephemeral);
        }
    }

    /// A tool catalog is read on the provider's tool-provider route, which
    /// any principal may open; runner calls stay on the management surface.
    #[test]
    fn a_tool_catalog_goes_to_the_tool_provider_route() {
        assert_eq!(
            route_target(cortexkit_role_tool_provider::ROLE, "aft"),
            RouteTarget::ToolProvider {
                module_id: "aft".into()
            }
        );
        assert_eq!(
            route_target(LLM_RUNNER_ROLE.0, "broca"),
            RouteTarget::ManagementSurface {
                module_id: "broca".into()
            }
        );
    }

    #[test]
    fn a_tool_provider_request_is_a_tool_call() {
        let params = json!({"params": {}, "preset": "reader"});
        let body: serde_json::Value = serde_json::from_slice(&request_body(
            cortexkit_role_tool_provider::ROLE,
            cortexkit_role_tool_provider::ops::TOOL_CATALOG,
            &params,
        ))
        .unwrap();
        assert_eq!(
            body,
            json!({"name": "tool.catalog", "arguments": {"params": {}, "preset": "reader"}})
        );
        let body: serde_json::Value =
            serde_json::from_slice(&request_body(LLM_RUNNER_ROLE.0, "session.read", &params))
                .unwrap();
        assert_eq!(body["method"], "session.read");
        assert_eq!(body["params"], params);
    }

    #[tokio::test]
    async fn folder_only_catalog_uses_project_tier() {
        let root =
            std::env::temp_dir().join(format!("ck-mc-folder-catalog-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".cortexkit")).unwrap();
        std::fs::write(root.join("user.jsonc"), "{}").unwrap();
        std::fs::write(
            root.join(".cortexkit/magic-context.jsonc"),
            r#"{"prompt_surface":{"default":"light"}}"#,
        )
        .unwrap();
        let client = SubcRunnerClient::new(
            root.join("unused-connection"),
            Arc::new(ChildScopes::new("test-config")),
        );
        let handler = Handler::new(Module::new(
            client,
            crate::config::Config::Files(crate::config::Loader::with_user_path(
                root.join("user.jsonc"),
            )),
            None,
            None,
        ));
        let route = Route {
            session: SessionRef::new("runner", "test", "catalog"),
            project: None,
            workdir: Some(root.to_string_lossy().into_owned()),
            agent_id: None,
        };
        let arguments = json!({"preset":"worker","composition":{"providers":[{"provider":"magic-context","tools":[{"name":"ctx_reduce"},{"name":"ctx_expand"},{"name":"ctx_search"},{"name":"ctx_keep"}]}],"compaction":{"provider":"magic-context"}},"system_text":{"preset":"worker"}});
        let call = tool_call(
            &serde_json::to_vec(&json!({"name":"tool.catalog","arguments": arguments})).unwrap(),
        )
        .unwrap();
        let expected = handler
            .module
            .catalog(route.workdir.as_deref(), &arguments)
            .unwrap();
        assert_ne!(expected, handler.module.catalog(None, &arguments).unwrap());
        assert_eq!(
            handler.role_op(&route, &call, None).await.unwrap().unwrap(),
            expected
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
#[path = "transport_tool_pin_tests.rs"]
mod tool_pin_tests;

#[cfg(test)]
mod agent_surface_tests {
    use super::*;

    /// The schema-pin checks run before a tool does: a pin naming another
    /// tool is a malformed call, and a pin this build can't serve is refused
    /// by name.
    #[tokio::test]
    async fn a_call_is_checked_against_its_schema_pin_before_it_runs() {
        let handler = Handler::new(Module::new(
            SubcRunnerClient::new(
                std::env::temp_dir().join("ck-mc-pin-unused"),
                Arc::new(ChildScopes::new("test-pin")),
            ),
            crate::config::Config::from(crate::pass::Settings::default()),
            None,
            None,
        ));
        let route = Route {
            session: SessionRef::new("runner", "test", "pin"),
            project: None,
            workdir: None,
            agent_id: None,
        };
        let call = |pin: &str| {
            serde_json::to_vec(&json!({
                "name": "ctx_note",
                "arguments": {"action": "read"},
                "schema_pin": pin,
            }))
            .unwrap()
        };
        let other =
            cortexkit_role_tool_provider::call::SchemaPin::new("ctx_memory", "0".repeat(64), 1)
                .encode()
                .unwrap();
        let refused = handler.tool(&route, &call(&other)).await.err().unwrap();
        assert_eq!(refused.code, "invalid_request");
        let stale =
            cortexkit_role_tool_provider::call::SchemaPin::new("ctx_note", "0".repeat(64), 1)
                .encode()
                .unwrap();
        let refused = handler.tool(&route, &call(&stale)).await.err().unwrap();
        assert_eq!(refused.code, "tool_schema_changed");
    }

    /// A forked quick question may call only the tools the catalog marks
    /// read-only: a fork call to any other tool is refused by name before it
    /// runs, and so is a malformed marker.
    #[tokio::test]
    async fn a_fork_call_runs_only_a_read_only_tool() {
        let handler = Handler::new(Module::new(
            SubcRunnerClient::new(
                std::env::temp_dir().join("ck-mc-fork-unused"),
                Arc::new(ChildScopes::new("test-fork")),
            ),
            crate::config::Config::from(crate::pass::Settings::default()),
            None,
            None,
        ));
        let route = Route {
            session: SessionRef::new("runner", "test", "fork"),
            project: None,
            workdir: None,
            agent_id: None,
        };
        let call = |name: &str, arguments: Value, fork_id: Value| {
            serde_json::to_vec(&json!({
                "name": name,
                "arguments": arguments,
                "fork_id": fork_id,
            }))
            .unwrap()
        };
        for (name, arguments) in [
            ("ctx_note", json!({"action": "read"})),
            ("ctx_memory", json!({"action": "list"})),
            ("ctx_reduce", json!({"drop": "1"})),
            ("ctx_keep", json!({"tags": "1", "note": "n"})),
        ] {
            let refused = handler
                .tool(&route, &call(name, arguments, json!("fork-1")))
                .await
                .err()
                .unwrap();
            assert_eq!(refused.code, "fork_call_refused", "{name}");
            assert_eq!(
                refused.detail,
                Some(json!({"tool": name, "reason": "not_read_only"})),
                "{name}"
            );
        }
        for malformed in [json!("not valid"), json!(null), json!(7)] {
            let refused = handler
                .tool(
                    &route,
                    &call("ctx_search", json!({"query": "q"}), malformed.clone()),
                )
                .await
                .err()
                .unwrap();
            assert_eq!(refused.code, "invalid_request", "{malformed}");
            assert_eq!(refused.detail.unwrap()["field"], "fork_id", "{malformed}");
        }
        // A marked tool runs: with no context store, ctx_search answers its
        // own tool error rather than a refusal.
        let answer = handler
            .tool(
                &route,
                &call("ctx_search", json!({"query": "q"}), json!("fork-1")),
            )
            .await
            .unwrap();
        let result: Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(result["isError"], json!(true), "{result}");
        assert!(result
            .to_string()
            .contains("ctx_search needs the context store"));
    }

    #[test]
    fn unknown_tool_is_a_protocol_refusal() {
        let refusal = super::refusal(crate::module::ModuleError::UnknownTool(
            "ctx_missing".into(),
        ));
        assert_eq!(refusal.code, "unknown_tool");
    }
}

#[cfg(test)]
#[path = "transport_app_relay_tests.rs"]
mod app_relay_tests;
#[cfg(test)]
#[path = "import/transport_tests.rs"]
mod import_transport_tests;

#[cfg(test)]
#[path = "transport_operator_app_tests.rs"]
mod operator_app_tests;

#[cfg(test)]
mod app_read_tests {
    use super::*;

    #[test]
    fn app_read_head_is_declared_and_uses_the_states_admission() {
        let manifest = serde_json::to_value(super::manifest("magic-context")).unwrap();
        let service = manifest["provides"]
            .as_array()
            .unwrap()
            .iter()
            .find(|role| role["service_id"] == "mc-app-read")
            .unwrap();
        for method in ["context.head", "context.head_section", "context.states"] {
            assert!(service["operations"]
                .as_array()
                .unwrap()
                .contains(&json!(method)));
            // Admission precedes method decoding, so a forbidden caller cannot
            // enter either read, regardless of the requested session.
            let mut bind = request();
            bind.principal = Some(Principal::Unverified);
            assert_eq!(app_admission(&bind).unwrap_err().code, "not_permitted");
        }
    }

    #[test]
    fn app_read_oversized_replies_name_the_method_and_use_the_size_refusal() {
        for method in [
            "context.head",
            "context.head_section",
            "session_data.read",
            "context.watch",
        ] {
            let refusal =
                crate::app_read::reply_bytes(method, json!("x".repeat(512 * 1024))).unwrap_err();
            assert_eq!(refusal.code, "reply_too_large");
            assert!(refusal.message.contains(method));
        }
        assert!(crate::app_read::reply_bytes("context.head", json!({})).is_ok());
    }

    fn request() -> RouteBindRequest {
        let mut request = RouteBindRequest::new(
            subc_client_rs::RouteHandle::detached(10, 1),
            RouteTarget::InternalService {
                module_id: crate::MODULE_ID.into(),
                service_id: "mc-app-read".into(),
            },
            BindIdentity::new("", "alfonso-desktop"),
        );
        request.principal = Some(Principal::Direct);
        request.role_versions = Some(std::collections::BTreeMap::from([(
            "mc-app-read".into(),
            "v1".into(),
        )]));
        operator_app_tests::with_desktop_stamp(request)
    }

    #[test]
    fn app_read_admits_stamped_direct_and_attested_apps_only() {
        let mut request = request();
        let direct = app_admission(&request).unwrap();
        assert_eq!(direct.quota(), "direct");
        request.peer.operator_app = None;
        request.principal = Some(Principal::Reserved {
            module_id: "callosum".into(),
        });
        for harness in ["other", "", "fed-worker:device-a", "fed-app"] {
            request.identity = BindIdentity::new(harness, "app");
            assert_eq!(app_admission(&request).err().unwrap().code, "not_permitted");
        }
        for harness in ["fed-phone:device-a", "fed-app:device-a"] {
            request.principal = Some(Principal::Reserved {
                module_id: "callosum".into(),
            });
            request.identity = BindIdentity::new(harness, "app");
            let caller = app_admission(&request).unwrap();
            assert_eq!(caller.quota(), harness);
            for principal in [
                None,
                Some(Principal::Unverified),
                Some(Principal::Reserved {
                    module_id: "untrusted-module".into(),
                }),
            ] {
                request.principal = principal;
                assert_eq!(app_admission(&request).err().unwrap().code, "not_permitted");
            }
        }
    }

    /// The phone's reads come through Callosum, which relays only management
    /// operations: ck-mc's own unscoped management surface is an app route.
    #[test]
    fn app_read_admits_ck_mcs_own_management_surface_for_the_phone() {
        let mut request = request();
        request.target = RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        request.role_versions = None;
        request.principal = Some(Principal::Reserved {
            module_id: "callosum".into(),
        });
        request.identity.harness = "fed-phone:device-1".into();
        assert!(app_admission(&request).unwrap().management);
        request.target = RouteTarget::ManagementSurface {
            module_id: "other".into(),
        };
        assert_eq!(app_admission(&request).err().unwrap().code, "not_permitted");
        request.target = RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        request.identity.harness = "opencode".into();
        assert_eq!(app_admission(&request).err().unwrap().code, "not_permitted");
    }

    #[test]
    fn the_manifest_declares_omitted_parts_once_beside_compaction() {
        let manifest = serde_json::to_value(super::manifest("magic-context")).unwrap();
        let claims = manifest["capabilities"]["provides"].as_array().unwrap();
        let omitted = "compaction-omitted-parts/v1";
        assert_eq!(claims.iter().filter(|claim| *claim == omitted).count(), 1);
        assert!(claims
            .windows(2)
            .any(|pair| pair[0] == "compaction-provider/v2" && pair[1] == omitted));
    }

    #[test]
    fn the_manifest_declares_relayed_app_reads_as_management_queries() {
        let manifest = serde_json::to_value(super::manifest("magic-context")).unwrap();
        let surface = manifest["provides"]
            .as_array()
            .unwrap()
            .iter()
            .find(|role| role["role"] == "management_surface")
            .expect("a management surface");
        let mut operations: Vec<(String, String)> = surface["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|op| {
                (
                    op["name"].as_str().unwrap().to_owned(),
                    op["kind"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        operations.sort();
        assert_eq!(
            operations,
            [
                // Astrocyte's read of the attribution facts.
                ("attribution.read".into(), "query".into()),
                ("chat.erase".into(), "mutate".into()),
                ("commands.describe".into(), "query".into()),
                ("commands.preview".into(), "query".into()),
                ("commands.run".into(), "mutate".into()),
                ("context.cache_why".into(), "query".into()),
                ("context.compartment".into(), "query".into()),
                ("context.head".into(), "query".into()),
                ("context.head_section".into(), "query".into()),
                ("context.search".into(), "query".into()),
                ("context.states".into(), "query".into()),
                ("context.watch".into(), "query".into()),
                // The two reads that flows may call.
                ("diagnostics.findings".into(), "query".into()),
                ("docs_proposals.state".into(), "query".into()),
                ("dreamer.run".into(), "query".into()),
                ("dreamer.runs".into(), "query".into()),
                ("dreamer.status".into(), "query".into()),
                ("events_get".into(), "query".into()),
                ("facts.page".into(), "query".into()),
                ("memories.fit".into(), "query".into()),
                ("memories.get".into(), "query".into()),
                ("memories.page".into(), "query".into()),
                ("memories.stats".into(), "query".into()),
                ("notes.page".into(), "query".into()),
                ("observations.page".into(), "query".into()),
                ("project.removal_review".into(), "query".into()),
                ("project.removal_status".into(), "query".into()),
                ("projects.list".into(), "query".into()),
                // The local pre-restore inventory, not an app read.
                ("restore.here".into(), "query".into()),
                ("session_data.read".into(), "query".into()),
                ("sessions.page".into(), "query".into()),
            ]
        );
    }

    #[test]
    fn app_read_refuses_wrong_targets_and_all_scopes_including_flows() {
        for target in [
            RouteTarget::InternalService {
                module_id: "other".into(),
                service_id: "mc-app-read".into(),
            },
            RouteTarget::ToolProvider {
                module_id: crate::MODULE_ID.into(),
            },
        ] {
            let mut request = request();
            request.target = target;
            assert_eq!(app_admission(&request).err().unwrap().code, "not_permitted");
        }
        let mut scoped = request();
        let mut scope = subc_protocol::scope::ScopeStamp::new(
            Principal::Direct,
            "scope",
            1,
            subc_protocol::scope::ScopeKind::Head,
        );
        scoped.scope = Some(scope.clone());
        assert_eq!(app_admission(&scoped).err().unwrap().code, "not_permitted");
        scope.attributes.flow_id = Some("flow".into());
        scoped.scope = Some(scope);
        assert_eq!(app_admission(&scoped).err().unwrap().code, "not_permitted");
    }

    #[test]
    fn app_read_accepts_omitted_role_versions_on_the_exact_internal_target() {
        let mut request = request();
        request.role_versions = None;
        assert!(app_admission(&request).is_ok());
    }

    #[test]
    fn app_read_refuses_a_supplied_wrong_version() {
        let mut request = request();
        request.role_versions = Some(std::collections::BTreeMap::from([(
            "mc-app-read".into(),
            "v2".into(),
        )]));
        assert_eq!(app_admission(&request).err().unwrap().code, "not_permitted");
    }

    #[test]
    fn app_read_refuses_any_supplied_additional_role() {
        let mut request = request();
        request.role_versions = Some(std::collections::BTreeMap::from([
            ("mc-app-read".into(), "v1".into()),
            ("tool-provider".into(), "v1".into()),
        ]));
        assert_eq!(app_admission(&request).err().unwrap().code, "not_permitted");
    }
}

#[cfg(test)]
mod user_commands_tests {
    use super::*;

    fn handler() -> Handler {
        Handler::new(Module::new(
            SubcRunnerClient::new(
                PathBuf::from("unused-user-command-connection"),
                Arc::new(ChildScopes::new("user-commands")),
            ),
            crate::pass::Settings::default(),
            None,
            None,
        ))
    }

    fn route(principal: Principal) -> RouteBindRequest {
        let mut request = RouteBindRequest::new(
            subc_client_rs::RouteHandle::detached(10, 1),
            RouteTarget::ManagementSurface {
                module_id: crate::MODULE_ID.into(),
            },
            BindIdentity::new("", "command-test"),
        );
        request.principal = Some(principal);
        request
    }

    #[tokio::test]
    async fn restore_inventory_is_a_local_management_query_without_app_privileges() {
        use cortexkit_restore::run::HereReply;
        let handler = handler();
        let body = br#"{"method":"restore.here","params":{}}"#;
        let direct = route(Principal::Direct).with_call_mode(CallMode::Classic);
        let channel = direct.handle.channel;
        assert_eq!(
            format!("{:?}", handler.on_bind(&direct).await),
            format!("{:?}", BindDecision::accept())
        );
        assert!(!handler.app_bound.lock().unwrap().contains_key(&channel));
        let response = handler
            .routed(
                channel,
                body,
                crate::user_commands::delete_approval::Check::NoRoute,
            )
            .await;
        let Some(HandlerOutcome::Response(bytes)) = response else {
            panic!("the inventory query did not answer");
        };
        assert_eq!(HereReply::read(&bytes).unwrap().here_now.len(), 3);
        handler.on_route_gone(&direct.handle).await;
        assert!(handler
            .routed(
                channel,
                body,
                crate::user_commands::delete_approval::Check::NoRoute
            )
            .await
            .is_none());

        // Each of these takes the channel over while the direct route still
        // stands, and none may count: neither another module nor a call that
        // comes out of a chat.
        let reserved = route(Principal::Reserved {
            module_id: "another-module".into(),
        });
        let mut from_a_chat = route(Principal::Direct).with_call_mode(CallMode::Classic);
        from_a_chat.scope = Some(subc_protocol::scope::ScopeStamp::new(
            Principal::Direct,
            "scope",
            1,
            subc_protocol::scope::ScopeKind::Head,
        ));
        for other in [reserved, from_a_chat] {
            handler.on_bind(&direct).await;
            handler.on_bind(&other).await;
            assert!(handler
                .routed(
                    channel,
                    body,
                    crate::user_commands::delete_approval::Check::NoRoute
                )
                .await
                .is_none());
        }
    }

    #[tokio::test]
    async fn user_commands_management_dispatch_admits_occipital_and_keeps_discovery() {
        let handler = handler();
        let request = route(Principal::Reserved {
            module_id: "occipital".into(),
        });
        handler.on_bind(&request).await;
        let result = handler
            .command(10, br#"{"method":"commands.describe","params":{}}"#)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result,
            serde_json::to_value(crate::user_commands::describe()).unwrap()
        );
        assert!(handler
            .command(10, br#"{"method":"transform.declare","params":{}}"#)
            .await
            .is_none());
        assert!(handler
            .dispatch(10, br#"{"method":"role.describe","params":{}}"#)
            .await
            .is_ok());
        assert!(handler.command(10, b"invalid json").await.unwrap().is_err());
    }

    #[tokio::test]
    async fn user_commands_management_dispatch_refuses_other_callers_before_params() {
        let handler = handler();
        for caller in [
            Principal::Direct,
            Principal::Unverified,
            Principal::Reserved {
                module_id: "callosum".into(),
            },
            Principal::Reserved {
                module_id: "other".into(),
            },
        ] {
            handler.on_bind(&route(caller)).await;
            for method in cortexkit_role_user_commands::MODULE_OPS {
                let body = serde_json::to_vec(&json!({"method":method,"params":42})).unwrap();
                let result = handler.command(10, &body).await.unwrap().unwrap_err();
                assert_eq!(result.code, "caller_not_admitted");
            }
        }
        handler.on_bind(&route(Principal::Direct)).await;
        assert!(handler
            .command(10, br#"{"method":"session_data.read","params":{}}"#)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn dreamer_lab_refuses_remote_and_relayed_callers_before_decoding_the_spec() {
        let handler = handler();
        let body =
            br#"{"method":"commands.run","params":{"id":"dreamer_lab_run","args":{"spec":42}}}"#;
        for (principal, harness) in [
            (Principal::Direct, "ck"),
            (
                Principal::Reserved {
                    module_id: "callosum".into(),
                },
                "fed-phone:paired",
            ),
            (
                Principal::Reserved {
                    module_id: "callosum".into(),
                },
                "fed-app:remote",
            ),
            (
                Principal::Reserved {
                    module_id: "occipital".into(),
                },
                "local-looking-label",
            ),
        ] {
            let mut request = route(principal).with_call_mode(subc_client_rs::CallMode::Classic);
            request.identity.harness = harness.into();
            handler.on_bind(&request).await;
            let error = handler.command(10, body).await.unwrap().unwrap_err();
            assert_eq!(error.code, "caller_not_admitted", "{harness}");
        }
        let commands = crate::user_commands::describe();
        assert!(!commands
            .commands
            .iter()
            .any(|command| command.id == "dreamer_lab_run"));
    }

    #[cfg(unix)]
    fn lab_owner_bind() -> RouteBindRequest {
        let peer =
            serde_json::from_value(json!({"status":"observed","uid":local_lab_user().unwrap()}))
                .unwrap();
        route(Principal::Direct)
            .with_call_mode(subc_client_rs::CallMode::Classic)
            .with_peer(subc_protocol::peer::RouteBindPeer::new().with_observed_peer(Some(peer)))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unstamped_same_user_lab_route_serves_no_app_read() {
        let handler = handler();
        let request = lab_owner_bind();
        let channel = request.handle.channel;
        assert!(request.peer.operator_app.is_none());
        let decision = handler.on_bind(&request).await;
        assert_eq!(
            format!("{decision:?}"),
            format!("{:?}", BindDecision::accept())
        );
        assert!(handler.local_lab_routes.lock().unwrap().contains(&channel));
        assert!(!handler.context_bound.lock().unwrap().contains(&channel));
        assert!(!handler.app_bound.lock().unwrap().contains_key(&channel));

        for method in management_app_methods().chain([crate::app_read::docs::METHOD]) {
            let body = serde_json::to_vec(&json!({"method":method, "params":{}})).unwrap();
            // Follow the handler's dispatch order. The accepted lab route
            // has no app, context or session binding for the fallback to use.
            assert!(
                handler.flow_request(channel, &body).await.is_none(),
                "{method}"
            );
            assert!(
                handler.attribution_read(channel, &body).is_none(),
                "{method}"
            );
            assert!(handler.command(channel, &body).await.is_none(), "{method}");
            assert!(
                handler.agent_data(channel, &body).await.is_none(),
                "{method}"
            );
            let refusal = handler.dispatch(channel, &body).await.unwrap_err();
            assert_eq!(refusal.code, codes::ROUTE_UNBOUND, "{method}");
        }
    }

    #[cfg(unix)]
    const LAB_MALFORMED: &[u8] =
        br#"{"method":"commands.run","params":{"id":"dreamer_lab_run","args":{"spec":42}}}"#;

    #[cfg(unix)]
    macro_rules! lab_refuses_only {
        ($test:ident, $change:expr) => {
            #[tokio::test]
            async fn $test() {
                let handler = handler();
                let mut request = lab_owner_bind();
                ($change)(&mut request);
                handler.on_bind(&request).await;
                assert_eq!(
                    handler
                        .command(10, LAB_MALFORMED)
                        .await
                        .unwrap()
                        .unwrap_err()
                        .code,
                    "caller_not_admitted"
                );
            }
        };
    }

    #[cfg(unix)]
    lab_refuses_only!(
        dreamer_lab_refuses_only_wrong_principal,
        |r: &mut RouteBindRequest| r.principal = Some(Principal::Reserved {
            module_id: "occipital".into()
        })
    );
    #[cfg(unix)]
    lab_refuses_only!(
        dreamer_lab_refuses_only_scope,
        |r: &mut RouteBindRequest| r.scope = Some(subc_protocol::scope::ScopeStamp::new(
            Principal::Direct,
            "head",
            1,
            subc_protocol::scope::ScopeKind::Head
        ))
    );
    #[cfg(unix)]
    #[tokio::test]
    async fn dreamer_lab_refuses_only_non_classic() {
        // The daemon derives `classic` for an unscoped local peer. An
        // inconsistent bind must be refused before it installs a route.
        let request = lab_owner_bind().with_call_mode(CallMode::Codemode);
        assert_lab_run_bind_refused(&handler(), &request).await;
    }

    #[cfg(unix)]
    async fn assert_lab_run_bind_refused(handler: &Handler, request: &RouteBindRequest) {
        let decision = handler.on_bind(request).await;
        assert!(format!("{decision:?}").contains("codemode_route_not_admitted"));
        let channel = request.handle.channel;
        assert!(!handler.local_lab_routes.lock().unwrap().contains(&channel));
        assert!(handler.command(channel, LAB_MALFORMED).await.is_none());
    }
    #[cfg(unix)]
    lab_refuses_only!(
        dreamer_lab_refuses_only_unobserved_status,
        |r: &mut RouteBindRequest| r.peer.observed_peer.as_mut().unwrap().status =
            subc_protocol::peer::ObservedPeerStatus::Unobserved
    );
    #[cfg(unix)]
    lab_refuses_only!(
        dreamer_lab_refuses_only_wrong_uid,
        |r: &mut RouteBindRequest| r.peer.observed_peer.as_mut().unwrap().uid =
            Some(local_lab_user().unwrap() ^ 1)
    );
    #[cfg(unix)]
    lab_refuses_only!(
        dreamer_lab_refuses_only_absent_peer,
        |r: &mut RouteBindRequest| r.peer.observed_peer = None
    );

    #[cfg(unix)]
    #[tokio::test]
    async fn dreamer_lab_valid_bind_reaches_spec_decode() {
        let handler = handler();
        handler.on_bind(&lab_owner_bind()).await;
        assert_eq!(
            handler
                .command(10, LAB_MALFORMED)
                .await
                .unwrap()
                .unwrap_err()
                .code,
            "invalid_params"
        );
    }

    #[test]
    fn dreamer_lab_rejects_an_unknown_outer_envelope_field() {
        let body = br#"{"method":"commands.run","fork_id":"stray","params":{"id":"dreamer_lab_run","args":{"spec":"/example/spec.json"}}}"#;
        assert_eq!(
            crate::user_commands::dreamer::lab_requested(body),
            Some("dreamer_lab_run")
        );
        let error = crate::user_commands::dreamer::lab_path(body).unwrap_err();
        assert_eq!(error.code, "invalid_params");
        assert!(error.message.contains("fork_id"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dreamer_lab_requires_the_daemon_observed_local_owner_and_classic_mode() {
        let handler = handler();
        let uid = local_lab_user().unwrap();
        let with_peer = |principal, uid| {
            let peer = serde_json::from_value(json!({"status":"observed","uid":uid})).unwrap();
            route(principal)
                .with_call_mode(subc_client_rs::CallMode::Classic)
                .with_peer(subc_protocol::peer::RouteBindPeer::new().with_observed_peer(Some(peer)))
        };
        let body =
            br#"{"method":"commands.run","params":{"id":"dreamer_lab_run","args":{"spec":42}}}"#;
        let local = with_peer(Principal::Direct, uid);
        handler.on_bind(&local).await;
        assert_eq!(
            handler.command(10, body).await.unwrap().unwrap_err().code,
            "invalid_params"
        );
        for request in [
            with_peer(Principal::Direct, uid ^ 1),
            with_peer(Principal::Direct, uid).with_scope(subc_protocol::scope::ScopeStamp::new(
                Principal::Direct,
                "head",
                1,
                subc_protocol::scope::ScopeKind::Head,
            )),
            with_peer(
                Principal::Reserved {
                    module_id: "occipital".into(),
                },
                uid,
            ),
        ] {
            handler.on_bind(&request).await;
            assert_eq!(
                handler.command(10, body).await.unwrap().unwrap_err().code,
                "caller_not_admitted"
            );
        }
        let owner = Principal::Reserved {
            module_id: "prefrontal".into(),
        };
        let run = ScopeStamp::new(owner.clone(), "program", 1, ScopeKind::Ephemeral)
            .with_owner_authorized(true)
            .with_parent(Some(ScopeParent::new(owner, "head", 1)))
            .with_parent_state(Some(subc_protocol::scope::ParentState::Linked))
            .with_attributes(
                subc_protocol::scope::ScopeAttributes::new()
                    .with_agent_id(Some("agent".into()))
                    .with_run_id(Some("run".into()))
                    .with_delegates(true),
            );
        let request = route(Principal::Reserved {
            module_id: "basal".into(),
        })
        .with_scope(run);
        assert_eq!(request.call_mode, CallMode::Codemode);
        assert_lab_run_bind_refused(&handler, &request).await;
    }
}

#[cfg(test)]
mod attribution_read_tests {
    use super::*;

    fn handler(db: Option<crate::context_db::ContextDb>) -> Handler {
        Handler::new(Module::new(
            SubcRunnerClient::new(
                PathBuf::from("unused-attribution-connection"),
                Arc::new(ChildScopes::new("attribution")),
            ),
            crate::pass::Settings::default(),
            db,
            None,
        ))
    }

    async fn bind(handler: &Handler, channel: u16, target: RouteTarget, principal: Principal) {
        let mut request = RouteBindRequest::new(
            subc_client_rs::RouteHandle::detached(channel, 1),
            target,
            BindIdentity::new("", "attribution-test"),
        );
        request.principal = Some(principal);
        handler.on_bind(&request).await;
    }

    fn management() -> RouteTarget {
        RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        }
    }

    const READ: &[u8] = br#"{"method":"attribution.read","params":{"limit":1}}"#;

    /// Astrocyte's route to the management surface reads the facts; every
    /// other caller there is refused as an unadmitted user command is,
    /// before its params are read.
    #[tokio::test]
    async fn only_astrocyte_reads_attribution_facts_on_the_management_surface() {
        let dir = tempfile::tempdir().unwrap();
        let db =
            crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let head = SessionRef::new("broca", "pi", "head");
        let purpose = crate::attribution::Purpose::summary(&head, None, None);
        for name in ["head:mc-summary:a", "head:mc-summary:b"] {
            crate::attribution::tests::put(&db, &SessionRef::new("broca", "pi", name), &purpose, 1);
        }
        let handler = handler(Some(db));
        bind(
            &handler,
            10,
            management(),
            Principal::Reserved {
                module_id: "astrocyte".into(),
            },
        )
        .await;
        let Some(HandlerOutcome::Response(bytes)) = handler.attribution_read(10, READ) else {
            panic!("astrocyte gets a page");
        };
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["result"]["facts"].as_array().unwrap().len(), 1);
        assert_eq!(page["result"]["next"], "1");
        assert_eq!(page["result"]["through"], "2");
        assert!(handler
            .attribution_read(10, br#"{"method":"role.describe","params":{}}"#)
            .is_none());

        for (channel, caller) in [
            Principal::Direct,
            Principal::Unverified,
            Principal::Reserved {
                module_id: "occipital".into(),
            },
            Principal::Reserved {
                module_id: "callosum".into(),
            },
            Principal::Reserved {
                module_id: "other".into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let channel = 20 + channel as u16;
            bind(&handler, channel, management(), caller.clone()).await;
            // Bad params too: the caller is judged before they are read.
            let body = br#"{"method":"attribution.read","params":{"limit":"x"}}"#;
            match handler.attribution_read(channel, body) {
                Some(HandlerOutcome::Error { code, message }) => {
                    assert_eq!(code, "caller_not_admitted", "{caller:?}");
                    assert_eq!(message, "caller not admitted");
                }
                _ => panic!("{caller:?} is refused"),
            }
        }

        // A runner's route isn't the management surface: the read isn't
        // served there at all.
        bind(
            &handler,
            40,
            RouteTarget::ToolProvider {
                module_id: crate::MODULE_ID.into(),
            },
            Principal::Reserved {
                module_id: "astrocyte".into(),
            },
        )
        .await;
        assert!(handler.attribution_read(40, READ).is_none());
    }

    #[test]
    fn the_manifest_declares_the_read_as_a_management_query() {
        let manifest = serde_json::to_value(super::manifest("magic-context")).unwrap();
        let surface = manifest["provides"]
            .as_array()
            .unwrap()
            .iter()
            .find(|role| role["role"] == "management_surface")
            .unwrap();
        let declared = surface["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|operation| operation["name"] == "attribution.read")
            .expect("attribution.read is declared");
        assert_eq!(declared["kind"], "query");
    }
}

#[cfg(test)]
mod manifest_tests {
    #[test]
    fn codemode_tools_are_declared_once_with_the_head_catalog_schemas() {
        let mut config =
            crate::config::Config::from(crate::pass::Settings::default()).catalog_config(None);
        config.smart_notes_enabled = true;
        let catalog = crate::catalog::catalog_answer_bytes(
            &super::json!({"preset": "head", "params": {"tool_descs": "full", "compacting": true}}),
            &config,
        )
        .unwrap();
        let catalog: super::Value = serde_json::from_slice(&catalog).unwrap();

        for agent_data in [false, true] {
            let manifest =
                serde_json::to_value(super::offline_manifest_for("magic-context", agent_data))
                    .unwrap();
            let mut declarations = std::collections::BTreeMap::new();
            for role in manifest["provides"].as_array().unwrap() {
                for tool in role["tools"].as_array().into_iter().flatten() {
                    let name = tool["name"].as_str().unwrap();
                    assert!(
                        declarations.insert(name, (role, tool)).is_none(),
                        "duplicate manifest declaration for {name}"
                    );
                }
            }
            for name in ["ctx_expand", "ctx_search", "ctx_memory", "ctx_note"] {
                let (role, tool) = declarations
                    .get(name)
                    .unwrap_or_else(|| panic!("manifest does not declare {name}"));
                assert_eq!(role["role"], "tool_provider", "{name}");
                let catalog_tool = catalog["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|tool| tool["name"] == name)
                    .unwrap_or_else(|| panic!("catalog does not offer {name}"));
                assert_eq!(
                    serde_jcs::to_vec(&tool["schema"]).unwrap(),
                    serde_jcs::to_vec(&catalog_tool["input_schema"]).unwrap(),
                    "manifest schema differs from tool.catalog for {name}"
                );
            }
        }
    }

    #[test]
    fn callosum_declares_only_relayed_management_operations() {
        let manifest = super::manifest("magic-context");
        let management = manifest
            .provides
            .iter()
            .find_map(|role| match role {
                super::ProviderRole::ManagementSurface { operations, .. } => Some(operations),
                _ => None,
            })
            .expect("management surface");
        let declarations = manifest
            .provider_declarations
            .expect("provider declarations");
        let names: Vec<_> = declarations["callosum"]["phone_operations"]
            .as_array()
            .expect("Callosum operations")
            .iter()
            .map(|operation| operation["name"].as_str().expect("operation name"))
            .collect();
        for name in &names {
            assert!(
                management.iter().any(|operation| operation.name == *name),
                "Callosum operation {name} is missing from the management surface"
            );
        }

        for &name in crate::docs_proposals::flow::FLOW_ROUTE_METHODS
            .iter()
            .chain(cortexkit_role_user_commands::MODULE_OPS)
            .chain(std::iter::once(&crate::attribution::read::METHOD))
        {
            assert!(management.iter().any(|operation| operation.name == name));
            assert!(!names.contains(&name), "{name} is not a relayed read");
        }
        let docs = crate::app_read::docs::METHOD;
        assert!(super::app_methods().any(|name| name == docs));
        assert!(!names.contains(&docs), "{docs} is a local read only");
    }

    /// Routing refuses a consumer the calling module's catalog entry doesn't
    /// declare, so the summary consumer and each dreamer task's consumer
    /// must be in the manifest, valid for a routing that reads declarations,
    /// with their defaults and scheduling priorities on the wire.
    #[test]
    fn the_manifest_declares_its_consumers_to_routing() {
        let manifest = serde_json::to_value(super::manifest("magic-context")).unwrap();
        let slot = &manifest["role_declarations"]["routing/v1"];
        let consumers = slot["consumers"].as_array().unwrap();
        assert_eq!(
            consumers[0],
            serde_json::json!({
                "name": "magic-context.summary",
                "title": "Chat summaries",
                "description": "Keep long chats short",
                "iq": 40,
                "placement": "caller_runner",
                "tools": "none",
                "context_window": 64000,
                "priority": "blocking",
            })
        );
        assert_eq!(
            consumers[1],
            serde_json::json!({
                "name": "magic-context.dream",
                "title": "Nightly memory",
                "description": "Sorts and checks memories overnight",
            })
        );
        // One consumer per dreamer task kind, placed wherever routing picks.
        let dream: Vec<&str> = consumers[2..]
            .iter()
            .map(|consumer| consumer["name"].as_str().unwrap())
            .collect();
        // The lab's consumer comes last. It is declared like a task so that
        // routing can choose a model for a lab run and report its usage apart
        // from the scheduled tasks.
        let kinds: Vec<String> = crate::routing::DREAM_DEMANDS
            .iter()
            .chain(std::iter::once(&crate::routing::LAB_DEMAND))
            .map(|demand| crate::routing::dream_consumer(demand.kind))
            .collect();
        assert_eq!(dream, kinds);
        assert_eq!(consumers.last().unwrap()["title"], "Memory lab");
        assert!(consumers[2..]
            .iter()
            .all(|consumer| consumer.get("placement").is_none()));
        // Dreamer work yields a free model slot to anything more urgent.
        assert!(consumers[2..]
            .iter()
            .all(|consumer| consumer["priority"] == "background"));
        // No consumer states an output cap (see `routing::consumer_declarations`).
        assert!(consumers
            .iter()
            .all(|consumer| consumer.get("max_output_tokens").is_none()));
        let verify = consumers
            .iter()
            .find(|consumer| consumer["name"] == "magic-context.dream.verify")
            .unwrap();
        assert_eq!(
            verify,
            &serde_json::json!({
                "name": "magic-context.dream.verify",
                "title": "Memory verification",
                "iq": 60,
                "tools": "required",
                "context_window": 200000,
                "priority": "background",
            })
        );
        let parsed: cortexkit_role_routing::declarations::ConsumerDeclarations =
            serde_json::from_value(slot.clone()).unwrap();
        use cortexkit_role_routing::capabilities::{
            CONSUMER_DECLARATIONS, CONSUMER_DESCRIPTIONS, CONSUMER_PRIORITY, CONSUMER_TITLES,
        };
        parsed
            .validate_serving(&[
                CONSUMER_DECLARATIONS,
                CONSUMER_DESCRIPTIONS,
                CONSUMER_PRIORITY,
                CONSUMER_TITLES,
            ])
            .unwrap();
        // A router that doesn't serve one of these members leaves it out and
        // still takes the consumers.
        parsed.validate_serving(&[CONSUMER_DECLARATIONS]).unwrap();
    }

    #[test]
    fn nightly_routing_titles_match_the_settings_schema() {
        let schema: serde_json::Value =
            serde_json::from_str(crate::config::SETTINGS_SCHEMA_JSON).unwrap();
        let settings = schema
            .pointer("/properties/dreamer/properties/tasks/properties")
            .unwrap()
            .as_object()
            .unwrap();
        let manifest = serde_json::to_value(super::manifest("magic-context")).unwrap();
        let consumers = manifest["role_declarations"]["routing/v1"]["consumers"]
            .as_array()
            .unwrap();
        for (kind, task) in settings {
            let name = format!("magic-context.dream.{kind}");
            let consumer = consumers
                .iter()
                .find(|consumer| consumer["name"] == name)
                .unwrap_or_else(|| panic!("missing routing declaration for {name}"));
            assert_eq!(
                consumer["title"].as_str(),
                Some(task["title"].as_str().unwrap()),
                "{name}"
            );
        }
    }

    /// Core and runners find ck-mc by these claims in the daemon's module
    /// catalog. Each one missing makes core leave ck-mc out of every plan's
    /// matching item, silently.
    #[test]
    fn the_manifest_claims_every_role_ck_mc_serves() {
        let manifest = serde_json::to_value(super::manifest("magic-context")).unwrap();
        let provides: Vec<&str> = manifest["capabilities"]["provides"]
            .as_array()
            .expect("capabilities.provides")
            .iter()
            .filter_map(|claim| claim.as_str())
            .collect();
        for claim in [
            "compaction-provider/v2",
            "compaction-entry-speaks-for/v1",
            "compaction-host-parts/v1",
            "compaction-host-frame/v1",
            "compaction-signed-floor/v1",
            "compaction-sealed-history/v1",
            "compaction-notes-tokens/v1",
            "compaction-limits/v1",
            "compaction-media-limits/v1",
            "compaction-statement-seq/v1",
            "tool-provider/v1",
            "step-transform-provider/v2",
            "memory-pack/v1",
            "ck-catalog-consumer-check-replaces/v1",
        ] {
            assert!(provides.contains(&claim), "{claim} missing: {provides:?}");
        }
        assert!(
            !provides
                .iter()
                .any(|claim| claim.ends_with("-provider/v1") && *claim != "tool-provider/v1"),
            "an old contract version is still claimed: {provides:?}"
        );
    }

    #[test]
    fn the_manifest_advertises_doctor_checks_with_or_without_agent_data() {
        for agent_data in [false, true] {
            let manifest =
                serde_json::to_value(super::manifest_for("magic-context", agent_data)).unwrap();
            let claims = manifest["capabilities"]["provides"]
                .as_array()
                .expect("the module manifest should expose capability claims");
            assert_eq!(
                claims
                    .iter()
                    .filter(|claim| claim.as_str() == Some("doctor/v1"))
                    .count(),
                1,
                "ck doctor expects exactly one doctor/v1 capability (agent_data={agent_data})"
            );
        }
    }

    /// ck-mc declares that it can serve over the private registration
    /// channel a daemon hands it at spawn. The SDK registers over that
    /// channel and binds every outbound connection with a claim.
    #[test]
    fn the_manifest_declares_registration_channel_support() {
        for agent_data in [false, true] {
            let manifest = super::manifest_for("magic-context", agent_data);
            assert_eq!(manifest.registration_channel, Some(true));
        }
    }

    /// Keep the descriptive title and the project's own name distinct on the wire.
    #[test]
    fn the_manifest_carries_both_module_names_with_or_without_agent_data() {
        assert_eq!(crate::MODULE_DISPLAY_NAME, "Context and Memory Manager");
        for agent_data in [false, true] {
            let manifest = super::manifest_for("magic-context", agent_data);
            assert_eq!(
                manifest.display_name.as_deref(),
                Some(crate::MODULE_DISPLAY_NAME),
                "agent_data={agent_data}"
            );
            let wire = serde_json::to_value(&manifest).unwrap();
            assert_eq!(
                wire["display_name"].as_str(),
                Some(crate::MODULE_DISPLAY_NAME),
                "agent_data={agent_data}"
            );
            assert_eq!(
                wire["module_name"].as_str(),
                Some("Magic Context"),
                "agent_data={agent_data}"
            );
        }
    }
}

#[cfg(test)]
#[path = "transport_pack_preview_tests.rs"]
mod pack_preview_route_tests;

#[cfg(test)]
#[path = "transport_catalog_consumer_tests.rs"]
mod catalog_consumer_route_tests;

#[cfg(test)]
mod flow_tests {
    //! A route bound under a flow's scope reaches the two flow operations
    //! and nothing else, on every surface ck-mc serves, and only when the
    //! module that carries flow calls (Basal, `basal()` here) makes the call
    //! under a flow scope its owner authorized.

    use super::*;
    use subc_protocol::scope::{ScopeKind, ScopeStamp};

    const PROJECT: &str = "pj-flow";
    const HEAD: &str = "docs-agent";
    const OTHER: &str = "other-alfonso";
    const DATE: &str = "2026-12-10";

    #[path = "transport_diagnostic_flow_tests.rs"]
    mod diagnostic_flow_tests;

    fn fleet(agents: Value) -> Value {
        json!({"result": {"agents": agents}})
    }

    fn head(agent: &str, project: &str) -> Value {
        json!({"agentId": agent, "role": "head", "project": {"id": project}})
    }

    fn handler(dir: &std::path::Path) -> Handler {
        let db = crate::context_db::ContextDb::create_for_tests(&dir.join("context.db")).unwrap();
        db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            crate::docs_proposals::insert(
                &tx,
                &crate::docs_proposals::NewProposal {
                    project: PROJECT.into(),
                    run_id: None,
                    checkout: "/nonexistent/pj-flow".into(),
                    base_commit: "0".repeat(40),
                    created_at: 1,
                    documents: Vec::new(),
                    changes: Vec::new(),
                    dropped: Vec::new(),
                },
            )
            .unwrap();
            tx.commit().unwrap();
        });
        let mut client = SubcRunnerClient::new(
            PathBuf::from("unused-flow-connection"),
            Arc::new(ChildScopes::new("flow")),
        );
        client.fleet_reply = Some(Mutex::new(fleet(json!([head(HEAD, PROJECT)]))));
        Handler::new(Module::new(
            client,
            crate::pass::Settings::default(),
            Some(db),
            None,
        ))
    }

    fn flow_scope() -> ScopeStamp {
        let mut scope = ScopeStamp::new(
            basal(),
            "flow/4bc40b73e9a8e55f0cd2c5a3751e27ab/1",
            1,
            ScopeKind::Worker,
        );
        scope.owner_authorized = true;
        scope.attributes.flow_id = Some("flow-docs".into());
        scope.attributes.flow_version = Some(1);
        scope.attributes.flow_code_hash = Some("a".repeat(64));
        scope.attributes.flow_install_id = Some("4bc40b73e9a8e55f0cd2c5a3751e27ab".into());
        scope.attributes.agent_id = Some(HEAD.into());
        scope
    }

    fn basal() -> Principal {
        Principal::Reserved {
            module_id: "basal".into(),
        }
    }

    /// Bind a route on `channel` to `target`, declaring `role` when given.
    async fn bind(
        handler: &Handler,
        channel: u16,
        target: RouteTarget,
        role: Option<(&str, &str)>,
        principal: Principal,
        scope: ScopeStamp,
    ) {
        let mut request = RouteBindRequest::new(
            subc_client_rs::RouteHandle::detached(channel, 1),
            target,
            BindIdentity::new("flow", "flow-docs"),
        );
        request.principal = Some(principal);
        if scope.attributes.run_id.is_none() {
            request.call_mode = CallMode::Flow;
        }
        request.scope = Some(scope);
        request.role_versions = role.map(|(name, version)| {
            std::collections::BTreeMap::from([(name.to_owned(), version.to_owned())])
        });
        let decision = handler.on_bind(&request).await;
        assert!(format!("{decision:?}").contains("Accept"), "{decision:?}");
    }

    /// The answer's error code, or `ok` with its body.
    async fn call(handler: &Handler, channel: u16, body: Value) -> (String, Value) {
        let bytes = serde_json::to_vec(&body).unwrap();
        match handler
            .flow_request(channel, &bytes)
            .await
            .expect("a flow route")
        {
            HandlerOutcome::Response(reply) => {
                ("ok".into(), serde_json::from_slice(&reply).unwrap())
            }
            HandlerOutcome::Error { code, .. } | HandlerOutcome::ErrorWithDetail { code, .. } => {
                (code, Value::Null)
            }
            _ => panic!("unexpected answer"),
        }
    }

    fn events_get() -> Value {
        json!({"method": "events_get", "params": {
            "event_key": format!("{PROJECT}:1"), "event_name": "docs_proposal", "version": 1,
        }})
    }

    fn keeper_get() -> Value {
        json!({"method": "events_get", "params": {
            "event_key": format!("{PROJECT}:{DATE}"), "event_name": "memory_keeper_list", "version": 1,
        }})
    }

    fn proposal_state() -> Value {
        json!({"method": "docs_proposals.state", "params": {"proposal_id": 1}})
    }

    fn management() -> RouteTarget {
        RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        }
    }

    fn set_fleet(handler: &Handler, reply: Value) {
        *handler
            .module
            .runner_client()
            .fleet_reply
            .as_ref()
            .unwrap()
            .lock()
            .unwrap() = reply;
    }

    fn seal_list(handler: &Handler) {
        let db = handler.module.store_db().unwrap();
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO keeper_list_items(project_id,pass_date,kind,payload_json)
                 VALUES (?1,?2,'undecided','{\"id\":7,\"reason\":\"unsure\"}')",
                [PROJECT, DATE],
            )
        })
        .unwrap();
        crate::dreamer::tasks::keeper::daily_list::seal(db, PROJECT, DATE.parse().unwrap(), true)
            .unwrap();
    }

    async fn exchange(handler: &Handler, channel: u16, body: &Value) -> Value {
        let bytes = serde_json::to_vec(body).unwrap();
        match handler.flow_request(channel, &bytes).await.unwrap() {
            HandlerOutcome::Response(reply) => serde_json::from_slice(&reply).unwrap(),
            HandlerOutcome::Error { code, message } => {
                json!({"error": {"code": code, "message": message}})
            }
            other => panic!("unexpected answer: {other:?}"),
        }
    }

    async fn assert_recipient_scope(request: Value, unknown: Value) {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        seal_list(&handler);
        bind(&handler, 20, management(), None, basal(), flow_scope()).await;
        assert!(exchange(&handler, 20, &request)
            .await
            .get("result")
            .is_some());
        // Use the entire on-wire response to the missing row as the control.
        let missing = exchange(&handler, 20, &unknown).await;
        assert_eq!(missing["error"]["code"], "event_not_visible");
        for (agent_id, label, channel) in [
            (Some(OTHER), "another Alfonso", 21),
            (None, "agentless", 22),
        ] {
            let mut scope = flow_scope();
            scope.attributes.agent_id = agent_id.map(str::to_owned);
            bind(&handler, channel, management(), None, basal(), scope).await;
            assert_eq!(
                exchange(&handler, channel, &request).await,
                missing,
                "{label}"
            );
        }
        // Re-use the original bind: recipient eligibility follows the live fleet,
        // not the heads at bind time or when the body was stored.
        for (reply, label) in [
            (
                fleet(json!([head(HEAD, PROJECT), head(OTHER, PROJECT)])),
                "two heads",
            ),
            (fleet(json!([head(HEAD, "pj-other")])), "no head"),
            (fleet(json!([head(OTHER, PROJECT)])), "new head"),
            (Value::Null, "unavailable fleet"),
        ] {
            set_fleet(&handler, reply);
            assert_eq!(exchange(&handler, 20, &request).await, missing, "{label}");
        }
        set_fleet(&handler, fleet(json!([head(HEAD, PROJECT)])));
        assert!(exchange(&handler, 20, &request)
            .await
            .get("result")
            .is_some());
    }

    #[tokio::test]
    async fn keeper_lists_require_the_live_recipient() {
        let mut unknown = keeper_get();
        unknown["params"]["event_key"] = json!(format!("{PROJECT}:2026-12-11"));
        assert_recipient_scope(keeper_get(), unknown).await;
    }

    #[tokio::test]
    async fn docs_proposal_bodies_require_the_live_recipient() {
        let mut unknown = events_get();
        unknown["params"]["event_key"] = json!(format!("{PROJECT}:999"));
        assert_recipient_scope(events_get(), unknown).await;
    }

    #[tokio::test]
    async fn docs_proposal_state_requires_the_live_recipient() {
        let mut unknown = proposal_state();
        unknown["params"]["proposal_id"] = json!(999);
        assert_recipient_scope(proposal_state(), unknown).await;
    }

    #[tokio::test]
    async fn docs_proposal_alias_requires_the_joined_projects_head() {
        const JOINED: &str = "pj-joined";
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        crate::legacy_projects::joins::apply_project_join_for_test(
            handler.module.store_db().unwrap(),
            PROJECT,
            JOINED,
        );
        set_fleet(
            &handler,
            fleet(json!([head(OTHER, PROJECT), head(HEAD, JOINED)])),
        );
        bind(&handler, 20, management(), None, basal(), flow_scope()).await;
        let mut alias_head = flow_scope();
        alias_head.attributes.agent_id = Some(OTHER.into());
        bind(&handler, 21, management(), None, basal(), alias_head).await;
        let original_key = events_get();
        let mut joined_key = events_get();
        joined_key["params"]["event_key"] = json!(format!("{JOINED}:1"));
        let old = exchange(&handler, 20, &original_key).await;
        let new = exchange(&handler, 20, &joined_key).await;
        assert_eq!(old["result"]["event_key"], format!("{PROJECT}:1"));
        assert_eq!(new["result"]["event_key"], format!("{JOINED}:1"));
        assert_eq!(old["result"]["body"], new["result"]["body"]);
        assert_eq!(old["result"]["digest"], new["result"]["digest"]);
        assert_eq!(
            exchange(&handler, 21, &original_key).await["error"]["code"],
            "event_not_visible"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn recipient_refusals_log_once_per_operation_and_reason() {
        use crate::test_log::logged_async;

        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let mut other = flow_scope();
        other.attributes.agent_id = Some(OTHER.into());
        bind(&handler, 20, management(), None, basal(), other).await;
        let mut agentless = flow_scope();
        agentless.attributes.agent_id = None;
        bind(&handler, 21, management(), None, basal(), agentless).await;
        for (request, channel, op, reason) in [
            (events_get(), 20, "events_get", "different_head"),
            (events_get(), 21, "events_get", "missing_agent_id"),
            (
                proposal_state(),
                20,
                "docs_proposals.state",
                "different_head",
            ),
        ] {
            let (response, log) = logged_async(exchange(&handler, channel, &request)).await;
            assert_eq!(response["error"]["code"], "event_not_visible");
            assert_eq!(log.lines().count(), 1, "{log}");
            assert!(log.trim_start().starts_with("INFO "), "{log}");
            assert_eq!(
                log.split_once("ck-mc: flow read refused").unwrap().1.trim(),
                format!("op={op:?} code=\"event_not_visible\" reason={reason} suppressed=0"),
            );
            let (_, repeated) = logged_async(exchange(&handler, channel, &request)).await;
            assert!(repeated.is_empty(), "{repeated}");
        }
        tokio::time::advance(Duration::from_secs(60)).await;
        let (_, resumed) = logged_async(exchange(&handler, 20, &events_get())).await;
        assert_eq!(resumed.lines().count(), 1, "{resumed}");
        assert!(resumed.trim_end().ends_with(" suppressed=1"), "{resumed}");
    }

    #[tokio::test]
    async fn keeper_flow_read_wire_samples_are_current() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        seal_list(&handler);
        let request = keeper_get();
        let output = std::env::var_os("MC_FLOW_READ_SCOPE_OUT").map(PathBuf::from);
        let root = output.clone().unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-flow-read-scope-v1")
        });
        if output.is_some() {
            std::fs::create_dir_all(&root).unwrap();
        }
        let mut sums = String::new();
        for (name, agent, channel) in [
            ("events-get-admitted.json", HEAD, 20),
            ("events-get-refused.json", OTHER, 21),
        ] {
            let mut scope = flow_scope();
            scope.attributes.agent_id = Some(agent.into());
            bind(
                &handler,
                channel,
                management(),
                None,
                basal(),
                scope.clone(),
            )
            .await;
            let response = exchange(&handler, channel, &request).await;
            if agent == HEAD {
                assert_eq!(response["result"]["event_name"], "memory_keeper_list");
            } else {
                assert_eq!(response["error"]["code"], "event_not_visible");
            }
            let sample = json!({
                "bind": { "principal": basal(), "scope": scope },
                "request": request,
                "response": response,
            });
            let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap());
            let digest = crate::docs_proposals::sha256(bytes.as_bytes());
            sums.push_str(&format!("{digest}  {name}\n"));
            if output.is_some() {
                std::fs::write(root.join(name), &bytes).unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(root.join(name)).unwrap(),
                bytes,
                "stale {name}"
            );
        }
        if output.is_some() {
            std::fs::write(root.join("SHA256SUMS"), &sums).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(root.join("SHA256SUMS")).unwrap(),
            sums
        );
    }

    #[tokio::test]
    async fn a_flow_route_reads_a_proposal_and_its_state() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let management = RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        bind(&handler, 20, management, None, basal(), flow_scope()).await;
        let (code, reply) = call(&handler, 20, events_get()).await;
        assert_eq!(code, "ok");
        assert_eq!(reply["result"]["event_key"], format!("{PROJECT}:1"));
        assert_eq!(reply["result"]["event_name"], "docs_proposal");
        let (code, reply) = call(
            &handler,
            20,
            json!({"method": "docs_proposals.state", "params": {"proposal_id": 1}}),
        )
        .await;
        assert_eq!(code, "ok");
        assert_eq!(reply, json!({"result": {"state": "pending"}}));
    }

    #[tokio::test]
    async fn a_flow_route_reads_only_a_sealed_keeper_list_with_the_right_name_key_and_version() {
        use crate::dreamer::tasks::keeper::daily_list;
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let management = RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        bind(&handler, 20, management, None, basal(), flow_scope()).await;
        let key = format!("{PROJECT}:2026-12-10");
        let request = |name: &str, key: &str, version: u32| {
            json!({"method":"events_get","params":{
                "event_key":key,"event_name":name,"version":version,
            }})
        };
        let get = || request("memory_keeper_list", &key, 1);
        assert_eq!(call(&handler, 20, get()).await.0, "event_not_visible");
        let db = crate::context_db::ContextDb::open(&dir.path().join("context.db")).unwrap();
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO keeper_list_items(project_id,pass_date,kind,payload_json)
             VALUES (?1,'2026-12-10','undecided','{\"id\":7,\"reason\":\"unsure\"}')",
                [PROJECT],
            )
        })
        .unwrap();
        assert_eq!(call(&handler, 20, get()).await.0, "event_not_visible");
        daily_list::seal(&db, PROJECT, "2026-12-10".parse().unwrap(), true).unwrap();
        let event = db
            .with_connection(|conn| daily_list::by_key(conn, &key))
            .unwrap()
            .unwrap();
        let (code, reply) = call(&handler, 20, get()).await;
        assert_eq!(code, "ok");
        assert_eq!(
            reply["result"],
            json!({
                "body":event.body,"digest":event.digest,"event_key":key,
                "event_name":"memory_keeper_list","publication_state":"pending",
            })
        );
        for wrong in [
            request("docs_proposal", &key, 1),
            request("memory_keeper_list", &key, 2),
            request("memory_keeper_list", "wrong:2026-12-10", 1),
        ] {
            assert_eq!(call(&handler, 20, wrong).await.0, "event_not_visible");
        }
    }

    #[tokio::test]
    async fn every_other_call_on_a_flow_route_is_refused_on_every_surface() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let tool = RouteTarget::ToolProvider {
            module_id: crate::MODULE_ID.into(),
        };
        let management = RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        let app = RouteTarget::InternalService {
            module_id: crate::MODULE_ID.into(),
            service_id: crate::app_read::ROLE.0.into(),
        };
        bind(&handler, 30, tool, Some(TOOL_ROLE), basal(), flow_scope()).await;
        bind(&handler, 31, management, None, basal(), flow_scope()).await;
        bind(
            &handler,
            32,
            app,
            Some(crate::app_read::ROLE),
            basal(),
            flow_scope(),
        )
        .await;
        let cases = [
            // A `ctx_*` tool call on the tool provider.
            (
                30,
                json!({"name": "ctx_memory", "arguments": {"action": "list"}}),
            ),
            (30, json!({"name": "tool.catalog", "arguments": {}})),
            // An app read, a person's command, and a runner's op on the
            // management surface.
            (
                31,
                json!({"method": "memories.stats", "params": {"level": "global"}}),
            ),
            (31, json!({"method": "commands.describe", "params": {}})),
            (31, json!({"method": "compaction.setup", "params": {}})),
            (
                31,
                json!({"method": "subagent_invocations.read", "params": {}}),
            ),
            // An app read on the app-read service.
            (
                32,
                json!({"method": "dreamer.docs_proposal", "params": {"project": PROJECT}}),
            ),
            // A body that isn't a request.
            (31, json!("events_get")),
        ];
        for (channel, body) in cases {
            let (code, _) = call(&handler, channel, body.clone()).await;
            assert_eq!(code, "flow_route_not_admitted", "{body}");
        }
        // The flow operations are admitted on any surface the flow bound.
        assert_eq!(call(&handler, 30, events_get()).await.0, "ok");
        assert_eq!(call(&handler, 32, events_get()).await.0, "ok");
    }

    #[tokio::test]
    async fn a_flow_operation_needs_the_carrier_and_an_authorized_flow_scope() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let management = || RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        let mut unauthorized = flow_scope();
        unauthorized.owner_authorized = false;
        let mut foreign = flow_scope();
        foreign.owner = Principal::Direct;
        let mut codemode = flow_scope();
        codemode.attributes.run_id = Some("run-1".into());
        let cases = [
            (40, Principal::Direct, flow_scope(), "flow carrier"),
            (
                41,
                Principal::Reserved {
                    module_id: "callosum".into(),
                },
                flow_scope(),
                "flow carrier",
            ),
            (42, basal(), unauthorized, "owner_authorized"),
            (43, basal(), foreign, "owned by reserved:basal"),
            (44, basal(), codemode, "call mode `flow`"),
        ];
        let body = serde_json::to_vec(&events_get()).unwrap();
        for (channel, principal, scope, field) in cases {
            bind(&handler, channel, management(), None, principal, scope).await;
            match handler.flow_request(channel, &body).await {
                Some(HandlerOutcome::Error { code, message }) => {
                    assert_eq!(code, "caller_forbidden", "{field}");
                    assert!(message.contains(field), "{message}");
                }
                other => panic!("{field}: {other:?}"),
            }
        }
    }

    /// A flow scope like [`flow_scope`] but owned by `module_id`.
    fn owned_by(module_id: &str) -> ScopeStamp {
        let mut scope = flow_scope();
        scope.owner = Principal::Reserved {
            module_id: module_id.into(),
        };
        scope
    }

    #[tokio::test]
    async fn a_flow_scope_owned_by_basal_reaches_the_flow_operations() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let management = || RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        let state = || json!({"method": "docs_proposals.state", "params": {"proposal_id": 1}});
        bind(&handler, 60, management(), None, basal(), owned_by("basal")).await;
        assert_eq!(call(&handler, 60, events_get()).await.0, "ok");
        assert_eq!(call(&handler, 60, state()).await.0, "ok");
    }

    #[tokio::test]
    async fn diagnostics_findings_refuses_local_operator_app_phone_and_agent_callers() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let management = || RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        let request = |channel, principal, harness| {
            let mut request = RouteBindRequest::new(
                subc_client_rs::RouteHandle::detached(channel, 1),
                management(),
                BindIdentity::new(harness, "caller"),
            );
            request.principal = Some(principal);
            request
        };
        let mut local = request(60, Principal::Direct, "local");
        let peer =
            serde_json::from_value(json!({"status":"observed","uid":local_lab_user()})).unwrap();
        local.peer = subc_protocol::peer::RouteBindPeer::new().with_observed_peer(Some(peer));
        let desktop = super::operator_app_tests::with_desktop_stamp(request(
            61,
            Principal::Direct,
            "desktop",
        ));
        let phone = request(
            62,
            Principal::Reserved {
                module_id: "callosum".into(),
            },
            "fed-phone:phone",
        );
        let mut agent = request(63, basal(), "agent");
        let mut scope = ScopeStamp::new(basal(), "head/agent", 1, ScopeKind::Head);
        scope.owner_authorized = true;
        scope.attributes.agent_id = Some(HEAD.into());
        agent.scope = Some(scope);
        let body = br#"{"method":"diagnostics.findings","params":{"unknown":true}}"#;
        for request in [local, desktop, phone, agent] {
            handler.on_bind(&request).await;
            match handler
                .routed(
                    request.handle.channel,
                    body,
                    crate::user_commands::delete_approval::Check::NoRoute,
                )
                .await
            {
                Some(
                    HandlerOutcome::Error { code, .. }
                    | HandlerOutcome::ErrorWithDetail { code, .. },
                ) => {
                    assert_eq!(code, "caller_forbidden", "{request:?}");
                }
                other => panic!("{request:?}: {other:?}"),
            }
        }
        bind(&handler, 64, management(), None, basal(), flow_scope()).await;
        let (code, response) = call(
            &handler,
            64,
            json!({"method": crate::diagnostics_findings::OP}),
        )
        .await;
        assert_eq!(code, "ok");
        assert_eq!(response["result"]["window_ms"], 21_600_000);
        assert_eq!(response["result"]["findings"], json!([]));
        let (code, _) = call(&handler, 64, serde_json::from_slice(body).unwrap()).await;
        assert_eq!(code, "invalid_params");

        let mut unauthorized = flow_scope();
        unauthorized.owner_authorized = false;
        bind(&handler, 65, management(), None, basal(), unauthorized).await;
        assert_eq!(
            call(
                &handler,
                65,
                json!({"method": crate::diagnostics_findings::OP})
            )
            .await
            .0,
            "caller_forbidden"
        );
    }

    /// A flow scope any other module owns is refused, and the refusal names
    /// Basal as the required owner.
    #[tokio::test]
    async fn a_flow_scope_owned_by_another_module_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let management = || RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        for (channel, owner) in [
            (61, "prefrontal"),
            (62, "prefrontal-core"),
            (63, "callosum"),
            (64, "prefrontal-legacy"),
        ] {
            bind(
                &handler,
                channel,
                management(),
                None,
                basal(),
                owned_by(owner),
            )
            .await;
            for request in [
                events_get(),
                json!({"method": "docs_proposals.state", "params": {"proposal_id": 1}}),
            ] {
                let body = serde_json::to_vec(&request).unwrap();
                match handler.flow_request(channel, &body).await {
                    Some(HandlerOutcome::Error { code, message }) => {
                        assert_eq!(code, "caller_forbidden", "{owner}");
                        assert!(
                            message.contains("needs a scope owned by reserved:basal, got"),
                            "{message}"
                        );
                    }
                    other => panic!("{owner}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn a_flow_operation_requires_a_flow_id() {
        use crate::docs_proposals::flow::{authorize_caller, EVENTS_GET};

        let mut scope = flow_scope();
        scope.attributes.flow_id = None;
        // A stamp without a flow id is not bound as a flow route, so exercise
        // the authorization check directly.
        let message = authorize_caller(EVENTS_GET, Some(&basal()), Some(&scope)).unwrap_err();
        assert_eq!(message, "events_get needs a scope with `flow_id`");
    }

    #[tokio::test(start_paused = true)]
    async fn flow_refusals_log_once_and_suppress_repeats_without_logging_unknown_names() {
        use crate::test_log::logged_async;

        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let management = RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        bind(
            &handler,
            61,
            management,
            None,
            basal(),
            owned_by("prefrontal"),
        )
        .await;

        let event = serde_json::to_vec(&events_get()).unwrap();
        let (answer, first) = logged_async(handler.flow_request(61, &event)).await;
        let Some(HandlerOutcome::Error { code, message }) = answer else {
            panic!("a prefrontal-owned flow scope was admitted: {answer:?}");
        };
        assert_eq!(code, "caller_forbidden");
        assert_eq!(first.lines().count(), 1, "{first}");
        assert!(
            first.contains(r#"ck-mc: flow read refused op="events_get" code="caller_forbidden""#),
            "{first}"
        );
        assert!(first.contains(&message), "{first}");
        assert!(first.trim_end().ends_with(" suppressed=0"), "{first}");

        let (answer, repeated) = logged_async(handler.flow_request(61, &event)).await;
        assert!(matches!(answer, Some(HandlerOutcome::Error { .. })));
        assert!(repeated.is_empty(), "{repeated}");

        for (body, label, request_name) in [
            (
                br#"{"name":"events_get"}"#.as_slice(),
                "events_get",
                "events_get",
            ),
            (
                br#"{"method":"commands.describe"}"#.as_slice(),
                "commands.describe",
                "commands.describe",
            ),
            (
                br#"{"name":"private text from caller"}"#.as_slice(),
                "unknown",
                "private text from caller",
            ),
        ] {
            let (answer, log) = logged_async(handler.flow_request(61, body)).await;
            let Some(HandlerOutcome::Error { code, message }) = answer else {
                panic!("a third operation was admitted: {answer:?}");
            };
            assert_eq!(code, "flow_route_not_admitted");
            assert!(
                message.ends_with(&format!("not `{request_name}`")),
                "{message}"
            );
            assert_eq!(log.lines().count(), 1, "{log}");
            assert!(
                log.contains(&format!(
                    "ck-mc: flow read refused op={label:?} code=\"flow_route_not_admitted\""
                )),
                "{log}"
            );
            assert!(log.contains(&format!("not `{label}`")), "{log}");
            assert!(!log.contains("private text from caller"), "{log}");
            assert!(log.trim_end().ends_with(" suppressed=0"), "{log}");
        }
        let different_unknown = br#"{"kind":"other private text"}"#;
        let (answer, repeated) = logged_async(handler.flow_request(61, different_unknown)).await;
        assert!(matches!(answer, Some(HandlerOutcome::Error { .. })));
        assert!(repeated.is_empty(), "{repeated}");

        tokio::time::advance(Duration::from_secs(60)).await;
        for body in [event.as_slice(), different_unknown.as_slice()] {
            let (answer, resumed) = logged_async(handler.flow_request(61, body)).await;
            assert!(matches!(answer, Some(HandlerOutcome::Error { .. })));
            assert_eq!(resumed.lines().count(), 1, "{resumed}");
            assert!(resumed.trim_end().ends_with(" suppressed=1"), "{resumed}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn flow_admission_logs_once_per_flow_and_operation() {
        use crate::test_log::logged_async;

        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let management = || RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        };
        bind(&handler, 61, management(), None, basal(), flow_scope()).await;
        let mut other_flow = flow_scope();
        other_flow.attributes.flow_id = Some("other-flow".into());
        bind(&handler, 62, management(), None, basal(), other_flow).await;

        for (channel, body, op, flow_id) in [
            (61, events_get(), "events_get", "flow-docs"),
            (62, events_get(), "events_get", "other-flow"),
            (
                61,
                json!({"method": "docs_proposals.state", "params": {"proposal_id": 1}}),
                "docs_proposals.state",
                "flow-docs",
            ),
        ] {
            let ((code, _), first) = logged_async(call(&handler, channel, body)).await;
            assert_eq!(code, "ok");
            assert_eq!(first.lines().count(), 1, "{first}");
            assert_eq!(
                first
                    .split_once("ck-mc: flow read admitted")
                    .unwrap()
                    .1
                    .trim(),
                format!("op={op:?} flow_id={flow_id:?} suppressed=0"),
            );
            assert!(first.trim_start().starts_with("INFO "), "{first}");
        }

        let ((code, _), repeated) = logged_async(call(&handler, 61, events_get())).await;
        assert_eq!(code, "ok");
        assert!(repeated.is_empty(), "{repeated}");

        tokio::time::advance(Duration::from_secs(60)).await;
        let ((code, _), resumed) = logged_async(call(&handler, 61, events_get())).await;
        assert_eq!(code, "ok");
        assert_eq!(resumed.lines().count(), 1, "{resumed}");
        assert!(resumed.trim_end().ends_with(" suppressed=1"), "{resumed}");
    }

    #[tokio::test]
    async fn a_route_bound_under_no_flow_is_not_a_flow_route() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler(dir.path());
        let mut request = RouteBindRequest::new(
            subc_client_rs::RouteHandle::detached(50, 1),
            RouteTarget::ManagementSurface {
                module_id: crate::MODULE_ID.into(),
            },
            BindIdentity::new("", "command-test"),
        );
        request.principal = Some(basal());
        handler.on_bind(&request).await;
        assert!(handler.flow_request(50, b"{}").await.is_none());
    }

    #[test]
    fn the_manifest_declares_flow_scopes_the_flow_operations_and_the_events() {
        let manifest = serde_json::to_value(super::manifest("magic-context")).unwrap();
        let claims = manifest["capabilities"]["provides"].as_array().unwrap();
        assert!(claims.contains(&json!("flow-scopes/v1")));
        let surface = manifest["provides"]
            .as_array()
            .unwrap()
            .iter()
            .find(|role| role["role"] == "management_surface")
            .unwrap();
        for (op, description) in [
            (
                "events_get",
                "Memory lists and documentation proposals addressed to this Fonso",
            ),
            (
                "docs_proposals.state",
                "Whether a documentation proposal addressed to this Fonso is still pending",
            ),
            (
                crate::diagnostics_findings::OP,
                "Current Magic Context faults",
            ),
        ] {
            let declared = surface["operations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|operation| operation["name"] == op)
                .unwrap_or_else(|| panic!("{op} is declared"));
            assert_eq!(declared["kind"], "query", "{op}");
            assert_eq!(declared["description"], description, "{op}");
        }
        assert_eq!(
            manifest["events"],
            json!([{
                "name": "docs_proposal",
                "version": 1,
                "headers": ["agent", "event_key", "project_id"],
                "summary": "Magic Context suggests changes to a project's documents",
            }, {
                "name": "memory_keeper_list",
                "version": 1,
                "headers": ["agent", "event_key", "project_id"],
                "summary": "the daily list of memory suggestions is ready",
            }, {
                "name": "memory_changed",
                "version": 1,
                "headers": ["level", "owner_id", "revision"],
                "summary": "memories of a project, a workspace or the person change",
            }, {
                "name": "attribution_fact",
                "version": 1,
                "headers": [],
                "summary": "Magic Context starts a chat of its own for a Fonso, a task or a project",
            }])
        );
        subc_protocol::manifest::validate_hello_event_declarations(&json!({"manifest": manifest}))
            .unwrap();
    }
}
