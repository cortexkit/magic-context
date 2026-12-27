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

    #[tokio::test]
    async fn pending_backup_answers_health_and_refuses_a_bind() {
        use subc_client_rs::{BindIdentity, RouteTarget};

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
