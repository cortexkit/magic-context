use std::sync::{mpsc, Arc};
use std::time::Duration;

use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest, RunStatus, RunStatusRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_llm_runner::send_status::{SendStatusReply, SendStatusRequest};
use cortexkit_role_llm_runner::tool_calls::{ToolCallsPage, ToolCallsRequest};
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{SelectAnswer, SelectRequest},
};
use cortexkit_role_tool_provider::catalog::{CatalogAnswer, CatalogRequest};
use cortexkit_role_tool_provider::describe::RoleDescribe;
use serde_json::Value;

use crate::child_scopes::WorkerScope;
use crate::client::{
    Child, ChildCancel, ChildRetract, ClientError, CoreRefusal, DispatchCheck, DoorRefusal,
    EntorhinalRefusal, RunnerClient,
};
use crate::context_db::ContextDb;
use crate::dreamer::{
    engine::{Engine, Settings},
    lease::RoleLeases,
};
use crate::routing::{RouteError, Router};
use crate::runner_capabilities::SessionRetention;

/// A separate client allocation for one dispatch. Its last owner is the
/// dispatched task (or tasks if one tick starts several). Closing the channel
/// proves those tasks ended, not that they released their owners or succeeded.
pub(crate) struct DispatchClient<C> {
    client: Arc<C>,
    _alive: mpsc::Sender<()>,
}

pub(crate) struct DispatchFence(mpsc::Receiver<()>);

impl DispatchFence {
    pub(crate) fn observe<C>(client: &Arc<C>) -> (Arc<DispatchClient<C>>, Self) {
        let (alive, ended) = mpsc::channel();
        (
            Arc::new(DispatchClient {
                client: Arc::clone(client),
                _alive: alive,
            }),
            Self(ended),
        )
    }

    pub(crate) fn tick<C: RunnerClient + Router>(
        engine: &Arc<Engine>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        now: i64,
    ) -> Self {
        let (client, fence) = Self::observe(client);
        engine.tick(db, &client, settings, now);
        fence
    }

    pub(crate) async fn ended(self) {
        if self.0.try_recv() == Err(mpsc::TryRecvError::Disconnected) {
            return;
        }
        // A wall-clock watchdog diagnoses a stuck test only. An ordinary
        // thread can wait without holding back the paused Tokio test clock.
        let (report, closed) = tokio::sync::oneshot::channel();
        let watchdog = std::thread::spawn(move || {
            let _ = report.send(self.0.recv_timeout(Duration::from_secs(120)));
        });
        let result = closed.await.expect("dispatch watchdog dropped its result");
        watchdog.join().unwrap();
        assert_eq!(
            result,
            Err(mpsc::RecvTimeoutError::Disconnected),
            "the dispatch task no longer holds the last reference to its client; this fence needs a new signal"
        );
    }

    pub(crate) async fn settled(self, engine: &Engine) {
        self.ended().await;
        assert!(
            engine.is_idle_for_tests(),
            "dispatch ended without releasing its owner"
        );
    }
}

macro_rules! forward_async {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) $(-> $output:ty)?;)*) => {
        $(async fn $name(&self, $($arg: $ty),*) $(-> $output)? {
            self.client.$name($($arg),*).await
        })*
    };
}

// Forward even the methods that have trait defaults: a dispatch fence must
// not change what the fixture answers. Forward new trait methods here too.
impl<C: RunnerClient> RunnerClient for DispatchClient<C> {
    fn own_app_harness(&self) -> Option<&str> {
        self.client.own_app_harness()
    }

    fn runner_setup(&self, runner: &str) {
        self.client.runner_setup(runner);
    }

    fn run_ends(&self) -> Option<&crate::run_ends::RunEnds> {
        self.client.run_ends()
    }

    fn role_leases(&self) -> Arc<dyn RoleLeases> {
        self.client.role_leases()
    }

    fn door_stream(&self) -> String {
        self.client.door_stream()
    }

    forward_async! {
        fn own_app_call(method: &str, params: Value, timeout: Duration, check: Option<DispatchCheck>) -> Result<Value, ClientError>;
        fn send_child_task(child: &Child, request: SendRequest, creates_child: bool, check: Option<DispatchCheck>) -> Result<SendReply, ClientError>;
        fn child_done(child: &Child);
        fn notice_keep(session: &SessionRef) -> bool;
        fn turn_system_cleared(session: &SessionRef) -> bool;
        fn clock_note_delivery(session: &SessionRef) -> Option<Vec<cortexkit_role_llm_runner::delivery_order::Mode>>;
        fn child_cache_policy(child: &Child) -> bool;
        fn child_session_class(child: &Child) -> bool;
        fn child_on_spend_limit(child: &Child) -> bool;
        fn child_temperature(child: &Child) -> bool;
        fn child_plans(child: &Child) -> bool;
        fn end_worker_scope(scope: &WorkerScope) -> Result<(), ClientError>;
        fn tool_providers() -> Result<Vec<String>, ClientError>;
        fn provider_describe(child: &Child, provider: &str) -> Result<RoleDescribe, ClientError>;
        fn tool_catalog(child: &Child, provider: &str, request: &CatalogRequest) -> Result<CatalogAnswer, ClientError>;
        fn lab_tool_catalog(child: &Child, provider: &str, request: &CatalogRequest) -> Result<CatalogAnswer, ClientError>;
        fn child_session_retention(child: &Child) -> Option<SessionRetention>;
        fn read(session: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError>;
        fn apply_view(session: &SessionRef, request: ApplyViewRequest) -> Result<ApplyViewAnswer, ClientError>;
        fn applied_view(session: &SessionRef) -> Result<AppliedViewAnswer, ClientError>;
        fn send(session: &SessionRef, request: SendRequest) -> Result<SendReply, ClientError>;
        fn send_child(child: &Child, request: SendRequest) -> Result<SendReply, ClientError>;
        fn child_send_status(child: &Child, request: SendStatusRequest) -> Option<Result<SendStatusReply, ClientError>>;
        fn child_result(child: &Child, request: RunResultRequest) -> Result<RunResult, ClientError>;
        fn child_tool_calls_available(child: &Child) -> bool;
        fn child_tool_calls(child: &Child, request: ToolCallsRequest) -> Result<ToolCallsPage, ClientError>;
        fn child_status(child: &Child, request: RunStatusRequest) -> Result<RunStatus, ClientError>;
        fn cancel_child_run(child: &Child, run_id: &str) -> Result<bool, ClientError>;
        fn cancel_child_run_outcome(child: &Child, run_id: &str) -> Result<ChildCancel, ClientError>;
        fn retract_child_send(child: &Child, submission_id: &str) -> Result<ChildRetract, ClientError>;
        fn report_child_usage(request: ReportRequest);
        fn synapse_call(session: &SessionRef, module: &str, method: &str, params: Value) -> Result<Value, String>;
        fn synapse_lab_call(session: &SessionRef, module: &str, method: &str, params: Value, timeout: Duration) -> Result<Value, String>;
        fn synapse_embedding_call(module: &str, method: &str, params: Value, timeout: Duration) -> Result<Value, crate::embedding::synapse::Refusal>;
        fn entorhinal_call(session: &SessionRef, body: Vec<u8>) -> Option<Result<Vec<u8>, EntorhinalRefusal>>;
        fn ready_participants(capability: &str) -> Result<Vec<String>, String>;
        fn door_call(method: &str, params: Value, deadline: Duration) -> Result<Value, DoorRefusal>;
        fn core_call(method: &str, params: Value, deadline: Duration) -> Result<Value, CoreRefusal>;
    }
}

impl<C: Router> Router for DispatchClient<C> {
    forward_async! {
        fn select(request: SelectRequest) -> Result<SelectAnswer, RouteError>;
        fn report(request: ReportRequest);
    }
}
