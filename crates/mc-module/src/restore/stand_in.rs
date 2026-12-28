use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

#[cfg(feature = "managed-settings")]
use subc_client_rs::config;
use subc_client_rs::{
    async_trait, BindDecision, DrainNotice, HandlerOutcome, HealthReport, ModuleHandle,
    ModuleHandler, RequestCtx, RequestPools, ResumeRefused, RouteBindRequest, RouteHandle,
};

use crate::transport::Handler;

#[derive(Clone, Default)]
pub struct StandIn {
    inner: Arc<State>,
}

#[derive(Default)]
struct State {
    handler: OnceLock<Handler>,
    stopping: AtomicBool,
    #[cfg(feature = "managed-settings")]
    declared: Option<config::ConfigDeclareRequest>,
    #[cfg(feature = "managed-settings")]
    installed: tokio::sync::Notify,
}

impl StandIn {
    #[cfg(feature = "managed-settings")]
    pub fn declaring(declared: Option<config::ConfigDeclareRequest>) -> Self {
        Self {
            inner: Arc::new(State {
                declared,
                ..State::default()
            }),
        }
    }

    pub fn install(&self, handler: Handler) {
        assert!(self.inner.handler.set(handler).is_ok(), "installed twice");
        #[cfg(feature = "managed-settings")]
        self.inner.installed.notify_waiters();
    }

    pub fn stopping(&self) -> bool {
        self.inner.stopping.load(Ordering::Acquire)
    }

    async fn pause_scope_publication(&self) {
        if let Some(handler) = self.inner.handler.get() {
            handler.pause_scope_publication().await;
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn settings_handler(&self) -> &Handler {
        // Settings can arrive as soon as the connection is polled. Wait for
        // the loader with its vault attached instead of dropping those views.
        let installed = self.inner.installed.notified();
        if self.inner.handler.get().is_none() {
            installed.await;
        }
        self.inner
            .handler
            .get()
            .expect("notified after installation")
    }
}

const CODE: &str = "restore_in_progress";
const DETAIL: &str = "bringing back a backup";

#[async_trait]
impl ModuleHandler for StandIn {
    fn request_pools(&self) -> RequestPools {
        crate::user_commands::delete_approval::request_pools()
    }

    async fn health(&self) -> HealthReport {
        match self.inner.handler.get() {
            Some(handler) => handler.health().await,
            None => HealthReport {
                detail: Some(DETAIL.into()),
                ..HealthReport::ok()
            },
        }
    }

    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        match self.inner.handler.get() {
            Some(handler) => handler.on_bind(request).await,
            None => BindDecision::reject(CODE, DETAIL),
        }
    }

    async fn on_bound(&self, handle: &RouteHandle) {
        if let Some(handler) = self.inner.handler.get() {
            handler.on_bound(handle).await;
        }
    }

    async fn on_route_gone(&self, handle: &RouteHandle) {
        if let Some(handler) = self.inner.handler.get() {
            handler.on_route_gone(handle).await;
        }
    }

    async fn check_resume(&self, handle: &ModuleHandle) -> Result<(), ResumeRefused> {
        match self.inner.handler.get() {
            Some(handler) => handler.check_resume(handle).await,
            None => Ok(()),
        }
    }

    async fn on_upgrading(&self, _: subc_client_rs::UpgradeNotice) {
        self.pause_scope_publication().await;
    }

    async fn on_reconnected(
        &self,
        _: &ModuleHandle,
        _: Option<Result<subc_client_rs::ScopeSyncReply, subc_client_rs::ScopeCallError>>,
    ) {
        if let Some(handler) = self.inner.handler.get() {
            handler.resume_scope_publication().await;
        }
    }

    async fn on_draining_notice(&self, notice: DrainNotice) {
        self.inner.stopping.store(true, Ordering::Release);
        if let Some(handler) = self.inner.handler.get() {
            handler.on_draining_notice(notice).await;
        }
    }

    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        match self.inner.handler.get() {
            Some(handler) => handler.handle(ctx, body).await,
            None => HandlerOutcome::Error {
                code: CODE.into(),
                message: DETAIL.into(),
            },
        }
    }

    #[cfg(feature = "managed-settings")]
    fn config_declaration(&self) -> Option<config::ConfigDeclareRequest> {
        self.inner.declared.clone()
    }

    #[cfg(feature = "managed-settings")]
    async fn config_review(
        &self,
        request: config::ConfigReviewRequest,
    ) -> config::ConfigReviewReply {
        self.settings_handler().await.config_review(request).await
    }

    #[cfg(feature = "managed-settings")]
    async fn config_apply(&self, view: config::ConfigView) -> Result<(), Vec<String>> {
        self.settings_handler().await.config_apply(view).await
    }

    #[cfg(feature = "managed-settings")]
    async fn config_files(&self) {
        self.settings_handler().await.config_files().await;
    }

    #[cfg(feature = "managed-settings")]
    async fn on_config_state(&self, state: config::ConfigState) {
        self.settings_handler().await.on_config_state(state).await;
    }

    #[cfg(feature = "managed-settings")]
    async fn on_config_error(&self, error: config::ConfigError) {
        self.settings_handler().await.on_config_error(error).await;
    }

    #[cfg(feature = "managed-settings")]
    async fn on_project_config_error(&self, id: String, error: config::ConfigError) {
        self.settings_handler()
            .await
            .on_project_config_error(id, error)
            .await;
    }

    #[cfg(feature = "managed-settings")]
    async fn on_project_config_state(&self, id: String, state: config::ConfigState) {
        self.settings_handler()
            .await
            .on_project_config_state(id, state)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Publication {
        Paused,
        Resumed,
    }

    struct Publisher(tokio::sync::mpsc::UnboundedSender<Publication>);

    #[async_trait]
    impl crate::child_scopes::ScopePublisher for Publisher {
        async fn pause(&self) {
            self.0.send(Publication::Paused).unwrap();
        }

        fn resume(&self) {
            self.0.send(Publication::Resumed).unwrap();
        }

        async fn sync(
            &self,
            _: u64,
            _: Vec<subc_protocol::scope::ScopeRecord>,
        ) -> Result<Vec<Result<(), crate::child_scopes::ScopeError>>, crate::child_scopes::ScopeError>
        {
            panic!("the upgrade hooks don't publish scopes");
        }
    }

    #[tokio::test]
    async fn restore_registration_forwards_upgrade_publication_boundaries() {
        let stand_in = StandIn::default();
        let dir = tempfile::tempdir().unwrap();
        let scopes = Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID));
        let (emit, mut observed) = tokio::sync::mpsc::unbounded_channel();
        scopes.set_publisher(Arc::new(Publisher(emit)));
        let client =
            crate::transport::SubcRunnerClient::new(dir.path().join("connection.json"), scopes);
        stand_in.install(Handler::new(crate::module::Module::new(
            client,
            crate::config::Settings::default(),
            None,
            None,
        )));

        // The SDK owns the construction of the wire notice. The stand-in
        // only forwards the boundary, not the notice's deadline.
        stand_in.pause_scope_publication().await;
        assert_eq!(
            observed.try_recv().ok(),
            Some(Publication::Paused),
            "upgrading must fence the existing publisher"
        );
        let handle = std::cell::OnceCell::new();
        let mut wire = subc_client_rs::test_support::ModuleHarness::start(
            |received| {
                assert!(handle.set(received).is_ok());
                stand_in.clone()
            },
            [],
        )
        .await;
        stand_in.on_reconnected(handle.get().unwrap(), None).await;
        assert_eq!(
            observed.try_recv().ok(),
            Some(Publication::Resumed),
            "reconnecting must open the publication fence"
        );
        wire.shutdown().await;
    }

    #[tokio::test]
    async fn pending_backup_answers_health_and_refuses_a_bind() {
        use subc_protocol::{BindIdentity, RouteTarget};

        let stand_in = StandIn::default();
        assert_eq!(
            stand_in.health().await.detail.as_deref(),
            Some("bringing back a backup")
        );
        let bind = RouteBindRequest::new(
            RouteHandle::detached(7, 1),
            RouteTarget::ToolProvider {
                module_id: crate::MODULE_ID.into(),
            },
            BindIdentity::new("test-runner", "test-chat"),
        );
        assert!(format!("{:?}", stand_in.on_bind(&bind).await).contains("restore_in_progress"));
    }
}
