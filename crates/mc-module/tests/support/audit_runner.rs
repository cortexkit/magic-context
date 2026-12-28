//! In-process module driver for the focused runner regressions.

use std::path::Path;
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::notice::{NoticeAnswer, NoticeRequest};
use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::ride::{RideAnswer, RideRequest};
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::{ModelRef, SetupAnswer, SetupRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest};
use mc_mock_runner::model::Kind;
use mc_mock_runner::runner::{CallError, Host, Provider, Runner, SessionConfig, UserEdit};
use mc_mock_runner::script::{Step, ToolCall, Turn};
use mc_module::client::{Child, ClientError, RunnerClient};
use mc_module::context_db::ContextDb;
use mc_module::module::{Module, ModuleError};
use mc_module::pass::Settings;
use mc_module::route::{Project as RouteProject, Route};
use mc_module::routing::{RouteError, Router};
use mc_module::store::Store;
use serde_json::{json, Value};

#[derive(Clone, Default)]
pub(super) struct HostClient {
    host: Arc<Mutex<Option<Host>>>,
    /// The version of every view ck-mc handed over with `session.apply_view`.
    pub(super) offered: Arc<Mutex<Vec<u64>>>,
    /// `None` serves reads normally. `Some` counts injected timeouts for
    /// `session.applied_view`, so a test can prove it exercised the fault.
    pub(super) applied_view_failures: Arc<Mutex<Option<usize>>>,
}

impl HostClient {
    fn host(&self) -> Result<Host, ClientError> {
        self.host
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| ClientError::new("runner not attached"))
    }
}

/// A stand-in routing provider: always the session's own test model, with a
/// window large enough for a summarizer prompt.
impl Router for HostClient {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, RouteError> {
        let route = RouteRef::new("test", "test-model");
        let runner = RunnerRef::new(
            request.runners.unwrap_or_default()[0].clone(),
            route.clone(),
        );
        Ok(SelectAnswer::new(
            "d1".to_owned(),
            route,
            runner,
            400_000,
            32_000,
            u64::MAX,
            "test",
        ))
    }

    async fn report(&self, _: ReportRequest) {}
}

/// A request as the runner decodes it from its JSON.
fn through_wire<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
    serde_json::from_value(serde_json::to_value(value).expect("requests serialize"))
        .expect("the runner decodes what ck-mc sends")
}

/// An llm-runner answer as ck-mc reads it: wrapped as `{"result": …}`.
fn read_wrapped<T: serde::Serialize, A: serde::de::DeserializeOwned>(
    answer: &T,
) -> Result<A, ClientError> {
    let body = cortexkit_role_llm_runner::wire::reply_body(answer).expect("answers serialize");
    cortexkit_role_llm_runner::wire::read_reply(&body)
        .map_err(|error| ClientError::new(format!("{error:?}")))
}

impl RunnerClient for HostClient {
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        self.host()?
            .read(&request)
            .map_err(|refusal| ClientError::new(format!("{refusal:?}")))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.offered.lock().unwrap().push(request.view.version);
        Ok(self.host()?.apply_view(request))
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        if let Some(failures) = self.applied_view_failures.lock().unwrap().as_mut() {
            *failures += 1;
            return Err(ClientError::new("session.applied_view timed out"));
        }
        Ok(self.host()?.applied_view())
    }

    async fn send(
        &self,
        session: &SessionRef,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        let request: SendRequest = through_wire(&request);
        let reply = self
            .host()?
            .send(&session.session, request)
            .map_err(|refusal| ClientError::new(format!("{refusal:?}")))?;
        read_wrapped(&reply)
    }

    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        self.send(&child.session, request).await
    }

    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        let request: RunResultRequest = through_wire(&request);
        let result = self
            .host()?
            .run_result(&request)
            .ok_or_else(|| ClientError::new(format!("unknown run {}", request.run_id)))?;
        read_wrapped(&result)
    }
}

/// ck-mc in process, reached on one session's routes. Each notice is handled
/// before the runner's next step, which keeps the assertions exact.
pub(super) struct InProcess {
    pub(super) module: Mutex<Module<HostClient>>,
    pub(super) route: Route,
    pub(super) client: HostClient,
}

impl InProcess {
    pub(super) fn module(&self) -> Module<HostClient> {
        self.module.lock().unwrap().clone()
    }

    pub(super) fn new_module(
        client: HostClient,
        settings: Settings,
        stores: Option<&Path>,
    ) -> Module<HostClient> {
        let (db, store) = match stores {
            Some(dir) => {
                let db_path = dir.join("context.db");
                let db = if db_path.exists() {
                    ContextDb::open(&db_path).unwrap()
                } else {
                    ContextDb::create_for_tests(&db_path).unwrap()
                };
                (
                    Some(db),
                    Some(Store::open(&dir.join("sessions.db")).unwrap()),
                )
            }
            None => (None, None),
        };
        Module::new(client, settings, db, store)
    }
}

fn call_error(error: ModuleError) -> CallError {
    use cortexkit_role_compaction::wire::codes;
    match error {
        ModuleError::Tool(text) => CallError::new(text),
        ModuleError::UnknownPreset(preset) => CallError::refused(codes::UNKNOWN_PRESET, preset),
        ModuleError::UnknownSession => CallError::refused(codes::UNKNOWN_SESSION, "no Setup"),
        other => CallError::new(format!("{other:?}")),
    }
}

impl Provider for InProcess {
    async fn setup(&self, request: SetupRequest) -> Result<SetupAnswer, CallError> {
        self.module()
            .setup(self.route.clone(), request)
            .map_err(call_error)
    }

    async fn notice(&self, request: NoticeRequest) -> Result<NoticeAnswer, CallError> {
        let session = &self.route.session;
        let module = self.module();
        let answer = module.notice(session, request).map_err(call_error)?;
        if answer == NoticeAnswer::Received {
            module.idle(session).await.map_err(call_error)?;
        }
        Ok(answer)
    }

    async fn ride(&self, request: RideRequest) -> Result<RideAnswer, CallError> {
        self.module()
            .ride(&self.route.session, request)
            .await
            .map_err(call_error)
    }

    async fn tool(&self, name: &str, input: &Value) -> Result<String, CallError> {
        self.module()
            .tool(&self.route, name, input.clone())
            .await
            .map_err(call_error)
    }

    async fn pre_user(&self, _: &str, _: u64) -> Result<UserEdit, CallError> {
        Ok(UserEdit::default())
    }
}

pub(super) fn free() -> ProviderRules {
    ProviderRules::new(SignedParts::None, EditCost::Suffix)
}

/// The scenario suite's session: a worker's usable window is 39,000 tokens
/// (execute threshold 25,350), a head's 99,000 (threshold 64,350).
pub(super) fn config(preset: &str) -> SessionConfig {
    SessionConfig {
        session: SessionRef::new("mock-runner", "mock", "s1"),
        preset: preset.into(),
        model: ModelRef::new("test", "test-model"),
        context_window: if preset == "head" { 100_000 } else { 40_000 },
        output_reserve: 1_000,
        rules: free(),
        kind: Kind::OpenAi,
        cache_ttl_ms: 300_000,
        system_tokens: 500,
        tag_checkpoint: 0,
        moved_in: None,
        start_ms: 1_000_000,
        project: None,
        model_latency_ms: 0,
        templates: mc_module::nudges::templates(),
        accepts_images: None,
        view_anchor: true,
        view_in_setup: false,
    }
}

pub(super) async fn start(config: SessionConfig, stores: Option<&Path>) -> Runner<InProcess> {
    start_with(config, Settings::default(), stores).await
}

pub(super) async fn start_with(
    config: SessionConfig,
    settings: Settings,
    stores: Option<&Path>,
) -> Runner<InProcess> {
    let client = HostClient::default();
    let route = Route {
        session: config.session.clone(),
        project: config.project.as_ref().map(|project| RouteProject {
            id: project.id.clone(),
            root: project.root.clone(),
        }),
        workdir: config.project.as_ref().map(|project| project.root.clone()),
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let provider = InProcess {
        module: Mutex::new(InProcess::new_module(client.clone(), settings, stores)),
        route,
        client,
    };
    let runner = Runner::start(config, provider).await.unwrap();
    *runner.provider().client.host.lock().unwrap() = Some(runner.host().clone());
    runner
}

pub(super) fn user(text: &str) -> Step {
    Step::User { text: text.into() }
}

pub(super) fn answer() -> Step {
    Step::Model(Turn {
        text: Some("Done.".into()),
        output_tokens: 5,
        ..Turn::default()
    })
}

/// A read step with a tagged sentence, a tool call and a result of a chosen size.
pub(super) fn read_step(path: &str, bytes: usize) -> Step {
    Step::Model(Turn {
        reasoning_tokens: Some(50),
        text: Some("Reading the next file.".into()),
        tools: vec![ToolCall::ok(
            "read",
            json!({"path": path}),
            "x".repeat(bytes),
        )],
        output_tokens: 20,
        ..Turn::default()
    })
}

/// The start of the text the model sees for the part numbered `tag`.
pub(super) fn seen(host: &Host, tag: u64) -> Option<String> {
    host.rendered().iter().find_map(|message| {
        message
            .parts
            .iter()
            .find(|part| part.tag == Some(tag))
            .and_then(|part| message.wire_text(part))
            .map(|text| text.chars().take(60).collect())
    })
}
