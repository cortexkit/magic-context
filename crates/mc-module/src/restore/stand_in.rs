use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use cortexkit_role_compaction::wire::Refusal;
#[cfg(feature = "managed-settings")]
use subc_client_rs::config;
use subc_client_rs::{
    async_trait, BindDecision, DrainNotice, HandlerOutcome, HealthReport, ModuleHandle,
    ModuleHandler, RequestCtx, RequestPools, ResumeRefused, RouteBindRequest, RouteHandle,
};
use subc_protocol::RouteTarget;

use super::routes::HereRoutes;
use crate::damaged_store::{self, Damage};
use crate::transport::{refusal_outcome, Handler};

#[derive(Clone, Default)]
pub struct StandIn {
    inner: Arc<State>,
}

#[derive(Default)]
struct State {
    handler: OnceLock<Handler>,
    damage: OnceLock<Damage>,
    /// Where `mc.db` and `sessions.db` are, set with `damage`.
    stores: OnceLock<(PathBuf, PathBuf)>,
    /// The routes that may ask what a restore would replace.
    here_routes: HereRoutes,
    stopping: AtomicBool,
    #[cfg(feature = "managed-settings")]
    declared: Option<config::ConfigDeclareRequest>,
    #[cfg(feature = "managed-settings")]
    resolved: tokio::sync::Notify,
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
        assert!(
            self.inner.damage.get().is_none(),
            "cannot serve a damaged store"
        );
        assert!(self.inner.handler.set(handler).is_ok(), "installed twice");
        #[cfg(feature = "managed-settings")]
        self.inner.resolved.notify_waiters();
    }

    /// `stores` are the paths of `mc.db` and `sessions.db`.
    pub fn report_damage(&self, damage: Damage, stores: (PathBuf, PathBuf)) {
        assert!(self.inner.handler.get().is_none(), "already serving");
        assert!(
            self.inner.stores.set(stores).is_ok(),
            "damage reported twice"
        );
        assert!(
            self.inner.damage.set(damage).is_ok(),
            "damage reported twice"
        );
        #[cfg(feature = "managed-settings")]
        self.inner.resolved.notify_waiters();
    }

    fn refusal(&self) -> (&'static str, &'static str) {
        match self.inner.damage.get() {
            Some(damage) => (damaged_store::REFUSAL, damaged_store::summary(*damage)),
            None => (CODE, DETAIL),
        }
    }

    /// Admit the question what a restore would replace, and nothing else.
    /// `ck restore` asks it of every running module and stops for all of them
    /// when one refuses, but a damaged store is a reason to restore.
    fn bind_here(&self, request: &RouteBindRequest) -> bool {
        self.inner.here_routes.rebind(request.handle.channel);
        let admitted = self.inner.damage.get().is_some()
            && matches!(&request.target, RouteTarget::ManagementSurface { module_id }
                if module_id == crate::MODULE_ID)
            // The app never asks it, and would keep a route that refuses
            // everything else.
            && request.identity.harness != "alfonso-desktop"
            && self.inner.here_routes.bind(request);
        if admitted {
            let (code, detail) = self.refusal();
            self.inner
                .here_routes
                .refuse_others(request.handle.channel, Refusal::new(code, detail, None));
        }
        admitted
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
    async fn settings_handler(&self) -> Option<&Handler> {
        // Settings can arrive as soon as the connection is polled. Wait for
        // the loader with its vault attached instead of dropping those views.
        let resolved = self.inner.resolved.notified();
        if self.inner.handler.get().is_none() && self.inner.damage.get().is_none() {
            resolved.await;
        }
        self.inner.handler.get()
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
        if let Some(damage) = self.inner.damage.get() {
            return damaged_store::health(*damage);
        }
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
            None if self.bind_here(request) => BindDecision::accept(),
            None => {
                let (code, detail) = self.refusal();
                BindDecision::reject(code, detail)
            }
        }
    }

    async fn on_bound(&self, handle: &RouteHandle) {
        if let Some(handler) = self.inner.handler.get() {
            handler.on_bound(handle).await;
        }
    }

    async fn on_route_gone(&self, handle: &RouteHandle) {
        self.inner.here_routes.gone(handle);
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
            None => {
                let channel = ctx.route_handle().channel;
                let stores = || self.inner.stores.get().cloned();
                if let Some(answer) = self.inner.here_routes.answer(channel, &body, stores).await {
                    return answer.map_or_else(refusal_outcome, HandlerOutcome::Response);
                }
                let (code, detail) = self.refusal();
                HandlerOutcome::Error {
                    code: code.into(),
                    message: detail.into(),
                }
            }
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
        if let Some(handler) = self.settings_handler().await {
            handler.config_review(request).await
        } else {
            let (code, reason) = self.refusal();
            config::ConfigReviewReply::new(
                vec![],
                vec![config::ConfigReviewRefusal::new(
                    code,
                    vec![],
                    vec![reason.into()],
                )],
            )
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn config_apply(&self, view: config::ConfigView) -> Result<(), Vec<String>> {
        if let Some(handler) = self.settings_handler().await {
            handler.config_apply(view).await
        } else {
            // The daemon retains the applied view and will deliver it on restart.
            Ok(())
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn config_files(&self) {
        if let Some(handler) = self.settings_handler().await {
            handler.config_files().await;
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn on_config_state(&self, state: config::ConfigState) {
        if let Some(handler) = self.settings_handler().await {
            handler.on_config_state(state).await;
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn on_config_error(&self, error: config::ConfigError) {
        if let Some(handler) = self.settings_handler().await {
            handler.on_config_error(error).await;
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn on_project_config_error(&self, id: String, error: config::ConfigError) {
        if let Some(handler) = self.settings_handler().await {
            handler.on_project_config_error(id, error).await;
        }
    }

    #[cfg(feature = "managed-settings")]
    async fn on_project_config_state(&self, id: String, state: config::ConfigState) {
        if let Some(handler) = self.settings_handler().await {
            handler.on_project_config_state(id, state).await;
        }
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
            crate::pass::Settings::default(),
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

    #[tokio::test]
    async fn damaged_stand_in_refuses_binds_and_calls_and_exits_on_goodbye() {
        use subc_client_rs::test_support::ModuleHarness;
        use subc_protocol::{BindIdentity, ErrorBody, FrameType, RouteTarget};

        // Every new route is refused at its bind. Pass that by, to check a
        // request on a route that was bound before the damage was found.
        struct AlreadyBound(StandIn);
        #[async_trait]
        impl ModuleHandler for AlreadyBound {
            async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
                self.0.handle(ctx, body).await
            }
        }

        for store in [
            damaged_store::StoreFile::Context,
            damaged_store::StoreFile::Sessions,
        ] {
            let stand_in = StandIn::default();
            stand_in.report_damage(
                Damage {
                    store,
                    code: rusqlite::ffi::SQLITE_NOTADB,
                },
                Default::default(),
            );
            let bind = RouteBindRequest::new(
                RouteHandle::detached(7, 1),
                RouteTarget::ToolProvider {
                    module_id: crate::MODULE_ID.into(),
                },
                BindIdentity::new("test-runner", "test-chat"),
            );
            assert!(format!("{:?}", stand_in.on_bind(&bind).await).contains("store_damaged"));
            let mut wire = ModuleHarness::start(|_| AlreadyBound(stand_in), []).await;
            let route = wire.bind_route(bind).await;
            let corr = wire
                .send_request(route, br#"{"method":"restore.here","params":{}}"#.to_vec())
                .await;
            let reply = wire.read_reply(route, corr).await;
            assert_eq!(reply.header.ty, FrameType::Error);
            let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(error.code, "store_damaged");
            wire.shutdown().await;
        }
    }

    #[tokio::test]
    async fn a_damaged_module_says_what_a_restore_would_replace_and_nothing_else() {
        use cortexkit_restore::answer::HereNow;
        use cortexkit_restore::run::HereReply;
        use cortexkit_restore::What;
        use subc_client_rs::{test_support::ModuleHarness, CallMode};
        use subc_protocol::{BindIdentity, ErrorBody, FrameType, Principal};

        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("mc.db");
        std::fs::write(&context, b"this is not SQLite").unwrap();
        let sessions = dir.path().join("sessions.db");
        drop(crate::store::Store::open(&sessions).unwrap());
        let stand_in = StandIn::default();
        stand_in.report_damage(
            Damage {
                store: damaged_store::StoreFile::Context,
                code: rusqlite::ffi::SQLITE_NOTADB,
            },
            (context, sessions),
        );
        let bind = |harness: &str, principal| {
            let mut request = RouteBindRequest::new(
                RouteHandle::detached(7, 1),
                RouteTarget::ManagementSurface {
                    module_id: crate::MODULE_ID.into(),
                },
                BindIdentity::new(harness, "restore"),
            )
            .with_call_mode(CallMode::Classic);
            request.principal = Some(principal);
            request
        };

        let other_module = Principal::Reserved {
            module_id: "another-module".into(),
        };
        for request in [
            bind("alfonso-desktop", Principal::Direct),
            bind("", other_module),
        ] {
            let decision = format!("{:?}", stand_in.on_bind(&request).await);
            assert!(decision.contains("store_damaged"), "{decision}");
        }

        let mut wire = ModuleHarness::start(|_| stand_in, []).await;
        let route = wire.bind_route(bind("", Principal::Direct)).await;
        let corr = wire
            .send_request(route, br#"{"method":"restore.here","params":{}}"#.to_vec())
            .await;
        let reply = wire.read_reply(route, corr).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        assert_eq!(
            HereReply::read(&reply.body).unwrap().here_now,
            [
                HereNow::unreadable_store(),
                HereNow::counted(What::CHATS, 0)
            ]
        );
        let corr = wire
            .send_request(
                route,
                br#"{"method":"commands.describe","params":{}}"#.to_vec(),
            )
            .await;
        let reply = wire.read_reply(route, corr).await;
        assert_eq!(reply.header.ty, FrameType::Error);
        let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(error.code, "store_damaged");
        wire.shutdown().await;
    }

    #[cfg(feature = "managed-settings")]
    #[tokio::test(start_paused = true)]
    async fn damaged_settings_review_and_apply_do_not_wait_for_installation() {
        use config::{ConfigDeclareRequest, ConfigReviewRequest, ConfigStatus, ConfigView};
        use serde_json::json;
        use std::task::{Context, Poll, Waker};

        let stand_in = StandIn::declaring(Some(ConfigDeclareRequest::new(
            json!({}),
            "settings.json",
            vec![],
        )));
        assert!(stand_in.config_declaration().is_some());
        let mut cx = Context::from_waker(Waker::noop());
        let mut reviewed = stand_in.config_review(ConfigReviewRequest::new(0, vec![], None));
        assert!(
            reviewed.as_mut().poll(&mut cx).is_pending(),
            "the restore could still install its handler"
        );
        stand_in.report_damage(
            Damage {
                store: damaged_store::StoreFile::Context,
                code: rusqlite::ffi::SQLITE_NOTADB,
            },
            Default::default(),
        );
        // Poll directly so the scheduler of a waiting task cannot race the
        // assertion. Damage must resolve the waiting review on its next poll.
        let Poll::Ready(reply) = reviewed.as_mut().poll(&mut cx) else {
            panic!("a damaged stand-in should refuse the review at once");
        };
        assert_eq!(reply.refusals[0].code, "store_damaged");
        assert_eq!(
            reply.refusals[0].reasons,
            [damaged_store::summary(Damage {
                store: damaged_store::StoreFile::Context,
                code: rusqlite::ffi::SQLITE_NOTADB
            })]
        );
        let mut applied = stand_in.config_apply(ConfigView::new(
            1,
            json!({}),
            Default::default(),
            vec![],
            ConfigStatus::Active,
        ));
        assert_eq!(applied.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    }
}
